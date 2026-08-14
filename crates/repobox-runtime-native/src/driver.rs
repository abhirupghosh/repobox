use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use repobox_core::config::NativeConfig;
use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeServiceStatus, RuntimeStatus};
use repobox_core::{ErrorKind, RepoboxError, Result};
#[cfg(unix)]
use repobox_process::configure_native_process_group;
use repobox_process::{
    InterruptDelivery, ManagedRuntimeChild, NativeControlDriver, NativeControlIdentity,
    NativeControlRequest, NativeControlResponse, NativeRetentionCounters, OperationCancellation,
    RuntimeChildControl, RuntimeCleanupDriver, RuntimeCleanupFailure, RuntimeCleanupIdentity,
    RuntimeCleanupReport, RuntimeLogDriver, RuntimeLogOptions, RuntimeLogStream,
    cleanup_identity_ambiguous, native_child_control, native_control_state_invalid,
    native_inherits_stdin, native_runtime_forced_cleanup_incomplete, stop_interrupted_runtime,
    wait_native_managed_runtime_child,
};
use tokio::process::Command;

const DETACH_SUGGESTION: &str =
    "Run without --detach, or configure Docker Compose for managed background services.";

pub struct NativeRuntime {
    instance: String,
    program: String,
    arguments: Vec<String>,
    working_directory: PathBuf,
    interactive: bool,
    structured_output: bool,
    child_control: RuntimeChildControl,
    shared: Arc<Mutex<SharedState>>,
    active_follow: Arc<AtomicBool>,
}

struct SharedState {
    next_generation: u64,
    lifecycle: Lifecycle,
}

enum Lifecycle {
    Vacant {
        last_environment: Option<BTreeMap<String, String>>,
    },
    Starting {
        generation: u64,
        last_environment: Option<BTreeMap<String, String>>,
    },
    Owned {
        generation: u64,
        child: ManagedRuntimeChild,
        environment: BTreeMap<String, String>,
    },
    Claimed {
        generation: u64,
        owner: ClaimOwner,
    },
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ClaimOwner {
    Logs,
    Wait,
    Stop,
    Restart,
}

struct StartReservation {
    shared: Arc<Mutex<SharedState>>,
    generation: u64,
    active: bool,
}

impl StartReservation {
    fn store(
        mut self,
        child: ManagedRuntimeChild,
        environment: BTreeMap<String, String>,
    ) -> Result<()> {
        let mut shared = lock_state(&self.shared)?;
        match &shared.lifecycle {
            Lifecycle::Starting { generation, .. } if *generation == self.generation => {}
            _ => return Err(native_state_unavailable()),
        }
        shared.lifecycle = Lifecycle::Owned {
            generation: self.generation,
            child,
            environment,
        };
        self.active = false;
        Ok(())
    }
}

impl Drop for StartReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut shared) = self.shared.lock() {
            let last_environment = match &shared.lifecycle {
                Lifecycle::Starting {
                    generation,
                    last_environment,
                } if *generation == self.generation => last_environment.clone(),
                _ => return,
            };
            shared.lifecycle = Lifecycle::Vacant { last_environment };
        }
    }
}

struct ChildClaim {
    shared: Arc<Mutex<SharedState>>,
    generation: u64,
    environment: BTreeMap<String, String>,
    active: bool,
}

impl ChildClaim {
    fn restore(mut self, child: ManagedRuntimeChild) -> Result<()> {
        let mut shared = lock_state(&self.shared)?;
        match &shared.lifecycle {
            Lifecycle::Claimed { generation, .. } if *generation == self.generation => {}
            _ => return Err(native_state_unavailable()),
        }
        shared.lifecycle = Lifecycle::Owned {
            generation: self.generation,
            child,
            environment: self.environment.clone(),
        };
        self.active = false;
        Ok(())
    }
}

impl Drop for ChildClaim {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut shared) = self.shared.lock()
            && matches!(
                &shared.lifecycle,
                Lifecycle::Claimed { generation, .. } if *generation == self.generation
            )
        {
            shared.lifecycle = Lifecycle::Vacant {
                last_environment: Some(self.environment.clone()),
            };
        }
    }
}

impl NativeRuntime {
    pub fn new(
        instance: impl Into<String>,
        native: &NativeConfig,
        repository: &Path,
        structured_output: bool,
    ) -> Result<Self> {
        let (program, arguments) = native.command.split_first().ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "native_command_required",
                "native runtime command is empty",
            )
        })?;
        Ok(Self {
            instance: instance.into(),
            program: program.clone(),
            arguments: arguments.to_vec(),
            working_directory: repository.join(&native.working_directory),
            interactive: native.interactive,
            structured_output,
            child_control: native_child_control(native.interactive, structured_output),
            shared: Arc::new(Mutex::new(SharedState {
                next_generation: 1,
                lifecycle: Lifecycle::Vacant {
                    last_environment: None,
                },
            })),
            active_follow: Arc::new(AtomicBool::new(false)),
        })
    }

    fn claim_follow(&self) -> Result<NativeFollowGuard> {
        self.active_follow
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                native_control_state_invalid(
                    "the exact Native instance already has an active follow subscriber",
                )
            })?;
        Ok(NativeFollowGuard {
            active: Arc::clone(&self.active_follow),
        })
    }

    fn reserve_start(&self) -> Result<StartReservation> {
        let mut shared = lock_state(&self.shared)?;
        let last_environment = match &shared.lifecycle {
            Lifecycle::Vacant { last_environment } => last_environment.clone(),
            _ => return Err(native_already_started()),
        };
        let generation = shared.next_generation;
        shared.next_generation = shared.next_generation.wrapping_add(1).max(1);
        shared.lifecycle = Lifecycle::Starting {
            generation,
            last_environment,
        };
        Ok(StartReservation {
            shared: Arc::clone(&self.shared),
            generation,
            active: true,
        })
    }

    async fn spawn_managed(
        &self,
        environment: &BTreeMap<String, String>,
    ) -> Result<ManagedRuntimeChild> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .current_dir(&self.working_directory)
            .envs(environment)
            .kill_on_drop(true);
        #[cfg(unix)]
        configure_native_process_group(&mut command, self.child_control);
        if self.structured_output {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        } else {
            command
                .stdin(if native_inherits_stdin(self.interactive, false) {
                    Stdio::inherit()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
        }
        let child = command.spawn()?;
        ManagedRuntimeChild::new(child, self.child_control).await
    }

    fn claim_child(&self, owner: ClaimOwner) -> Result<(ManagedRuntimeChild, ChildClaim)> {
        let mut shared = lock_state(&self.shared)?;
        let placeholder = Lifecycle::Vacant {
            last_environment: None,
        };
        let lifecycle = std::mem::replace(&mut shared.lifecycle, placeholder);
        match lifecycle {
            Lifecycle::Owned {
                generation,
                child,
                environment,
            } => {
                shared.lifecycle = Lifecycle::Claimed { generation, owner };
                Ok((
                    child,
                    ChildClaim {
                        shared: Arc::clone(&self.shared),
                        generation,
                        environment,
                        active: true,
                    },
                ))
            }
            other => {
                let error = claim_error(&other, owner);
                shared.lifecycle = other;
                Err(error)
            }
        }
    }

    pub async fn wait_for_exit(&self, cancellation: &OperationCancellation) -> Result<()> {
        let (child, claim) = self.claim_child(ClaimOwner::Wait)?;
        let (status, interrupted) = wait_native_managed_runtime_child(child, cancellation).await?;
        drop(claim);
        if interrupted || status.success() {
            Ok(())
        } else {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "native_runtime_failed",
                format!("native command exited with {status}"),
            ))
        }
    }

    async fn stop_claimed(&self, mut child: ManagedRuntimeChild) -> Result<()> {
        let control = child.control();
        let (_, forced) = stop_interrupted_runtime(&mut child, InterruptDelivery::FORWARD).await?;
        if forced {
            Err(native_runtime_forced_cleanup_incomplete(control))
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
struct NativeFollowGuard {
    active: Arc<AtomicBool>,
}

impl Drop for NativeFollowGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

#[async_trait]
impl RuntimeDriver for NativeRuntime {
    fn name(&self) -> &'static str {
        "native"
    }

    fn instance(&self) -> &str {
        &self.instance
    }

    async fn detect(&self, _repository: &Path) -> Result<RuntimeDetection> {
        Ok(RuntimeDetection {
            driver: "native".to_owned(),
            files: Vec::new(),
            services: Vec::new(),
            warnings: Vec::new(),
        })
    }

    async fn status(&self) -> Result<RuntimeStatus> {
        let shared = lock_state(&self.shared)?;
        let state = match &shared.lifecycle {
            Lifecycle::Vacant { .. } => "exited",
            Lifecycle::Starting { .. } => "starting",
            Lifecycle::Owned { .. } => "unknown",
            Lifecycle::Claimed { owner, .. } => match owner {
                ClaimOwner::Logs => "streaming",
                ClaimOwner::Wait => "unknown",
                ClaimOwner::Stop => "stopping",
                ClaimOwner::Restart => "restarting",
            },
        };
        Ok(RuntimeStatus {
            // Ownership alone cannot prove that an unreaped child is still live. Preserve the
            // CLI's existing null native status instead of inventing a false liveness signal.
            running: false,
            services: vec![RuntimeServiceStatus {
                name: self.instance.clone(),
                state: state.to_owned(),
                health: None,
                instance: Some(self.instance.clone()),
            }],
        })
    }

    async fn start(&self, environment: &BTreeMap<String, String>, detach: bool) -> Result<()> {
        if detach {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "native_detach_unsupported",
                "--detach is not supported for native runtimes in v0.1",
            )
            .with_suggestion(DETACH_SUGGESTION));
        }
        let reservation = self.reserve_start()?;
        let child = self.spawn_managed(environment).await?;
        reservation.store(child, environment.clone())
    }

    async fn stop(&self) -> Result<()> {
        let (child, claim) = self.claim_child(ClaimOwner::Stop)?;
        let result = self.stop_claimed(child).await;
        drop(claim);
        result
    }

    async fn restart(&self, service: Option<&str>) -> Result<()> {
        if let Some(service) = service
            && service != self.instance
        {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "native_runtime_service_unknown",
                format!(
                    "native runtime instance `{}` has no service `{service}`",
                    self.instance
                ),
            )
            .with_suggestion(format!(
                "Retry without a service name or use `{}`.",
                self.instance
            )));
        }
        let (child, claim) = self.claim_child(ClaimOwner::Restart)?;
        self.stop_claimed(child).await?;
        let child = self.spawn_managed(&claim.environment).await?;
        claim.restore(child)
    }
}

#[async_trait]
impl RuntimeLogDriver for NativeRuntime {
    async fn take_log_stream(&self, _options: &RuntimeLogOptions) -> Result<RuntimeLogStream> {
        if !self.structured_output {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "native_log_stream_unavailable",
                "the native workload was started without piped output",
            )
            .with_suggestion(
                "Construct the native runtime for structured output before starting the workload.",
            ));
        }
        let (child, claim) = self.claim_child(ClaimOwner::Logs)?;
        Ok(RuntimeLogStream::from_managed(
            child,
            false,
            "native",
            "native_runtime_failed",
            "native runtime",
        )
        .with_release_on_drop(move || drop(claim)))
    }
}

#[async_trait]
impl RuntimeCleanupDriver for NativeRuntime {
    async fn cleanup(
        &self,
        identity: &RuntimeCleanupIdentity,
        cancellation: &OperationCancellation,
    ) -> std::result::Result<RuntimeCleanupReport, RuntimeCleanupFailure> {
        let fail = |error| RuntimeCleanupFailure {
            error,
            report: RuntimeCleanupReport::default(),
        };
        identity.validate().map_err(fail)?;
        if identity.driver_kind != "native"
            || identity.runtime_instance != self.instance
            || identity.driver_resource_id != self.instance
            || identity.authority.is_some()
        {
            return Err(fail(cleanup_identity_ambiguous(
                "native cleanup identity does not match this exact runtime instance",
            )));
        }
        cancellation.check().map_err(fail)?;
        if matches!(
            lock_state(&self.shared).map_err(fail)?.lifecycle,
            Lifecycle::Vacant { .. }
        ) {
            return Ok(RuntimeCleanupReport::default());
        }
        let (child, claim) = self.claim_child(ClaimOwner::Stop).map_err(fail)?;
        let result = self.stop_claimed(child).await.map_err(fail);
        drop(claim);
        result.map(|()| RuntimeCleanupReport::default())
    }
}

#[async_trait]
impl NativeControlDriver for NativeRuntime {
    async fn native_control(
        &self,
        identity: &NativeControlIdentity,
        request: &NativeControlRequest,
    ) -> Result<NativeControlResponse> {
        if identity.instance != self.instance {
            return Err(native_control_state_invalid(
                "the Native endpoint identity does not match this runtime instance",
            ));
        }
        match request {
            NativeControlRequest::Status => {
                let status = self.status().await?;
                let service = status.services.first();
                Ok(NativeControlResponse::Status {
                    phase: service
                        .map_or("exited", |service| service.state.as_str())
                        .to_owned(),
                    pid: None,
                    process_start_identity: None,
                    retention: NativeRetentionCounters::default(),
                })
            }
            NativeControlRequest::Tail { count } => {
                if *count > repobox_process::NATIVE_LOG_MAX_RECORDS {
                    return Err(native_control_state_invalid(
                        "the requested Native log tail exceeds the bounded retention limit",
                    ));
                }
                Ok(NativeControlResponse::Logs {
                    records: Vec::new(),
                    retention: NativeRetentionCounters::default(),
                })
            }
            NativeControlRequest::Follow => {
                let _follow = self.claim_follow()?;
                Ok(NativeControlResponse::Logs {
                    records: Vec::new(),
                    retention: NativeRetentionCounters::default(),
                })
            }
            NativeControlRequest::Restart => {
                self.restart(None).await?;
                Ok(NativeControlResponse::Acknowledged {
                    phase: "running".to_owned(),
                    pid: None,
                    process_start_identity: None,
                })
            }
            NativeControlRequest::Down | NativeControlRequest::Reconcile => {
                self.stop().await?;
                Ok(NativeControlResponse::Acknowledged {
                    phase: "down".to_owned(),
                    pid: None,
                    process_start_identity: None,
                })
            }
        }
    }
}

fn lock_state(shared: &Arc<Mutex<SharedState>>) -> Result<MutexGuard<'_, SharedState>> {
    shared.lock().map_err(|_| native_state_unavailable())
}

fn native_state_unavailable() -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "native_runtime_state_unavailable",
        "native runtime lifecycle state is unavailable",
    )
    .with_suggestion("Retry after the current Repobox process exits.")
}

fn native_already_started() -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Conflict,
        "native_runtime_already_started",
        "the native runtime already has an active workload",
    )
    .with_suggestion("Wait for, stop, or consume the active workload before starting another.")
}

fn claim_error(lifecycle: &Lifecycle, requested: ClaimOwner) -> RepoboxError {
    match lifecycle {
        Lifecycle::Vacant { .. } if requested == ClaimOwner::Logs => RepoboxError::new(
            ErrorKind::Runtime,
            "native_log_stream_already_taken",
            "the native workload log stream was already transferred",
        )
        .with_suggestion("Start a new native workload before requesting another stream."),
        Lifecycle::Vacant { .. } => RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_not_started",
            "the native runtime has no active workload",
        )
        .with_suggestion("Start the native runtime before waiting, stopping, or restarting it."),
        Lifecycle::Claimed { owner, .. } if *owner == ClaimOwner::Logs => RepoboxError::new(
            ErrorKind::Runtime,
            "native_log_stream_already_taken",
            "the native workload log stream was already transferred",
        )
        .with_suggestion("Start a new native workload before requesting another stream."),
        Lifecycle::Starting { .. } | Lifecycle::Claimed { .. } => RepoboxError::new(
            ErrorKind::Conflict,
            "native_runtime_child_already_claimed",
            "the native workload is already owned by another lifecycle operation",
        )
        .with_suggestion("Wait for the active native lifecycle operation to finish, then retry."),
        Lifecycle::Owned { .. } => unreachable!("owned lifecycle is claimed before validation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use repobox_process::RuntimeCleanupIdentity;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    fn native(command: &[&str]) -> NativeConfig {
        NativeConfig {
            command: command.iter().map(|part| (*part).to_owned()).collect(),
            interactive: false,
            working_directory: PathBuf::from("."),
        }
    }

    fn runtime(command: &[&str], structured: bool) -> NativeRuntime {
        NativeRuntime::new("native-test", &native(command), Path::new("."), structured).unwrap()
    }

    fn log_options() -> RuntimeLogOptions {
        RuntimeLogOptions {
            service: None,
            follow: true,
            tail: 200,
        }
    }

    #[test]
    fn duplicate_native_follow_is_refused() {
        let runtime = runtime(&["sh", "-c", "exit 0"], true);
        let first = runtime.claim_follow().unwrap();
        let duplicate = runtime.claim_follow().unwrap_err();
        assert_eq!(duplicate.code, "stack_state_invalid");
        assert!(duplicate.suggestion.is_some());
        drop(first);
        assert!(runtime.claim_follow().is_ok());
    }

    fn cleanup_identity() -> RuntimeCleanupIdentity {
        RuntimeCleanupIdentity::new(
            "00000000-0000-0000-0000-000000000001",
            "native-test",
            "native",
            "native-test",
            None,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn cleanup_is_bounded_stop_only() {
        let runtime = runtime(&["sh", "-c", "sleep 5"], false);
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let report = runtime
            .cleanup(&cleanup_identity(), &OperationCancellation::default())
            .await
            .unwrap();
        assert_eq!(report, RuntimeCleanupReport::default());
        let retry = runtime
            .cleanup(&cleanup_identity(), &OperationCancellation::default())
            .await
            .unwrap();
        assert_eq!(retry, RuntimeCleanupReport::default());
    }

    #[test]
    fn empty_command_returns_native_command_required() {
        let error = NativeRuntime::new("native", &native(&[]), Path::new("."), false)
            .err()
            .unwrap();
        assert_eq!(error.code, "native_command_required");
        assert_eq!(error.message, "native runtime command is empty");
    }

    #[tokio::test]
    async fn detach_returns_native_detach_unsupported() {
        let runtime = runtime(&["sh", "-c", "exit 0"], false);
        let error = runtime.start(&BTreeMap::new(), true).await.unwrap_err();
        assert_eq!(error.code, "native_detach_unsupported");
        assert_eq!(error.suggestion.as_deref(), Some(DETACH_SUGGESTION));
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        runtime
            .wait_for_exit(&OperationCancellation::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn nonzero_exit_returns_native_runtime_failed() {
        let runtime = runtime(&["sh", "-c", "exit 17"], false);
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let error = runtime
            .wait_for_exit(&OperationCancellation::default())
            .await
            .unwrap_err();
        assert_eq!(error.code, "native_runtime_failed");
        assert!(error.message.contains("17"));
    }

    #[tokio::test]
    async fn native_single_spawn_duplicate_start_and_log_take_are_refused() {
        let temporary = tempfile::tempdir().unwrap();
        let count = temporary.path().join("count");
        let command = format!("echo x >> '{}'; sleep 5", count.display());
        let runtime = runtime(&["sh", "-c", &command], true);
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let duplicate = runtime.start(&BTreeMap::new(), false).await.unwrap_err();
        assert_eq!(duplicate.code, "native_runtime_already_started");
        let stream = runtime.take_log_stream(&log_options()).await.unwrap();
        let Err(duplicate) = runtime.take_log_stream(&log_options()).await else {
            panic!("duplicate log transfer must fail");
        };
        assert_eq!(duplicate.code, "native_log_stream_already_taken");
        for _ in 0..20 {
            if count.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(stream);
        assert_eq!(std::fs::read_to_string(count).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn native_stop_and_wait_have_exclusive_child_ownership() {
        let runtime = Arc::new(runtime(&["sh", "-c", "sleep 5"], false));
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let waiting = {
            let runtime = Arc::clone(&runtime);
            tokio::spawn(async move {
                runtime
                    .wait_for_exit(&OperationCancellation::default())
                    .await
            })
        };
        tokio::task::yield_now().await;
        let error = runtime.stop().await.unwrap_err();
        assert_eq!(error.code, "native_runtime_child_already_claimed");
        waiting.abort();
        let _ = waiting.await;
    }

    #[tokio::test]
    async fn reaped_log_stream_releases_before_stream_drop() {
        let runtime = runtime(&["sh", "-c", "exit 0"], true);
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let mut stream = runtime.take_log_stream(&log_options()).await.unwrap();
        assert!(stream.wait().await.unwrap().success());
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        runtime.stop().await.unwrap();
        drop(stream);
    }

    #[tokio::test]
    async fn restart_reserves_lifecycle_until_replacement_is_owned() {
        let runtime = Arc::new(runtime(&["sh", "-c", "sleep 5"], false));
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let restarting = {
            let runtime = Arc::clone(&runtime);
            tokio::spawn(async move { runtime.restart(None).await })
        };
        tokio::task::yield_now().await;
        let duplicate = runtime.start(&BTreeMap::new(), false).await.unwrap_err();
        assert!(matches!(
            duplicate.code.as_str(),
            "native_runtime_already_started" | "native_runtime_child_already_claimed"
        ));
        restarting.await.unwrap().unwrap();
        runtime.stop().await.unwrap();
    }

    #[tokio::test]
    async fn failed_spawn_releases_start_reservation_for_retry() {
        let runtime = runtime(&["repobox-command-that-does-not-exist-p3-5"], false);
        let first = runtime.start(&BTreeMap::new(), false).await.unwrap_err();
        let second = runtime.start(&BTreeMap::new(), false).await.unwrap_err();
        assert_ne!(first.code, "native_runtime_already_started");
        assert_eq!(first.code, second.code);
    }

    #[tokio::test]
    async fn cancellation_reaps_and_releases_child_ownership() {
        let runtime = runtime(&["sh", "-c", "sleep 5"], false);
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let cancellation = OperationCancellation::default();
        cancellation.cancel();
        runtime.wait_for_exit(&cancellation).await.unwrap();
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        runtime.stop().await.unwrap();
    }

    #[tokio::test]
    async fn log_transfer_preserves_environment_directory_and_metadata() {
        let temporary = tempfile::tempdir().unwrap();
        let native = NativeConfig {
            command: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "printf '%s\\n%s\\n' \"$REPOBOX_NATIVE_TEST\" \"$PWD\"".to_owned(),
            ],
            interactive: false,
            working_directory: PathBuf::from("work"),
        };
        std::fs::create_dir(temporary.path().join("work")).unwrap();
        let runtime = NativeRuntime::new("member-api", &native, temporary.path(), true).unwrap();
        let environment = BTreeMap::from([(
            "REPOBOX_NATIVE_TEST".to_owned(),
            "preserved-value".to_owned(),
        )]);
        runtime.start(&environment, false).await.unwrap();
        let mut stream = runtime.take_log_stream(&log_options()).await.unwrap();
        assert!(!stream.compose_format);
        assert_eq!(stream.diagnostic_service, "native");
        assert_eq!(stream.failure_code, "native_runtime_failed");
        assert_eq!(stream.process_label, "native runtime");
        let mut stdout = String::new();
        stream
            .take_stdout()
            .unwrap()
            .read_to_string(&mut stdout)
            .await
            .unwrap();
        assert!(stream.wait().await.unwrap().success());
        let lines = stdout.lines().collect::<Vec<_>>();
        assert_eq!(lines[0], "preserved-value");
        assert_eq!(
            std::fs::canonicalize(lines[1]).unwrap(),
            std::fs::canonicalize(temporary.path().join("work")).unwrap()
        );
    }

    #[tokio::test]
    async fn human_stdio_refuses_log_transfer_without_claiming_child() {
        let runtime = runtime(&["sh", "-c", "sleep 5"], false);
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        let Err(error) = runtime.take_log_stream(&log_options()).await else {
            panic!("human stdio cannot produce a piped stream");
        };
        assert_eq!(error.code, "native_log_stream_unavailable");
        assert!(error.suggestion.is_some());
        runtime.stop().await.unwrap();
    }

    #[tokio::test]
    async fn status_never_infers_liveness_from_unreaped_ownership() {
        let runtime = runtime(&["sh", "-c", "exit 0"], false);
        runtime.start(&BTreeMap::new(), false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let status = runtime.status().await.unwrap();
        assert!(!status.running);
        assert_eq!(status.services[0].state, "unknown");
        runtime
            .wait_for_exit(&OperationCancellation::default())
            .await
            .unwrap();
    }
}
