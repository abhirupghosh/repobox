use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeServiceStatus, RuntimeStatus};
use repobox_core::{ErrorKind, RepoboxError, Result};
use repobox_process::{
    OperationCancellation, RuntimeCleanupAuthority, RuntimeCleanupDriver, RuntimeCleanupFailure,
    RuntimeCleanupIdentity, RuntimeCleanupReport, RuntimeDeclaredExternal, RuntimeOwnedResource,
    RuntimeResourceDisposition, RuntimeResourceKind, cleanup_identity_ambiguous,
};
use repobox_process::{RuntimeChildControl, RuntimeLogDriver, RuntimeLogOptions, RuntimeLogStream};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::detect::{detect_configuration, detect_repository, resolve_project};
use crate::model::{ComposeProject, ComposeService};

#[derive(Clone, Copy)]
enum ComposeStdio {
    Inherit,
    Null,
    Capture,
}

enum ComposeExecution {
    Status(ExitStatus),
    Output(Output),
}

#[derive(Clone, Copy)]
enum UnresolvedInterpolation {
    Reject,
    PreserveForLifecycle,
}

#[derive(Clone, Debug)]
pub struct ComposeRuntime {
    repository: PathBuf,
    files: Vec<PathBuf>,
    profiles: Vec<String>,
    project_name: String,
    remote_services: BTreeSet<String>,
    environment_by_service: BTreeMap<String, BTreeMap<String, String>>,
    global_environment: BTreeMap<String, String>,
    active_log_streams: Arc<Mutex<BTreeSet<RuntimeLogOptions>>>,
    cleanup_identity: Option<Arc<RuntimeCleanupIdentity>>,
    docker_program: PathBuf,
    image_bindings: Vec<ImageBindingService>,
    start_wait_timeout: Option<Duration>,
}

struct LogStreamReservation {
    active: Arc<Mutex<BTreeSet<RuntimeLogOptions>>>,
    options: Option<RuntimeLogOptions>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DockerResource {
    kind: RuntimeResourceKind,
    engine_name: String,
    immutable_id: Option<String>,
    labels: BTreeMap<String, String>,
    attachments: Vec<(RuntimeResourceKind, String)>,
    attached_container_ids: Vec<String>,
}

#[derive(Default)]
struct CleanupSnapshot {
    resources: Vec<DockerResource>,
}

struct ClassifiedCleanup {
    containers: Vec<DockerResource>,
    networks: Vec<DockerResource>,
    volumes: Vec<DockerResource>,
    externals: Vec<DockerResource>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DockerCaptureError {
    Io,
    LimitExceeded,
}

enum DockerCaptureOutcome {
    Complete(std::result::Result<(ExitStatus, Vec<u8>, Vec<u8>), DockerCaptureError>),
    Cancelled,
    TimedOut,
}

const DOCKER_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const DOCKER_OUTPUT_LIMIT: usize = 1024 * 1024;
const DOCKER_REAP_TIMEOUT: Duration = Duration::from_secs(2);

impl Drop for LogStreamReservation {
    fn drop(&mut self) {
        let Some(options) = self.options.take() else {
            return;
        };
        if let Ok(mut active) = self.active.lock() {
            active.remove(&options);
        }
    }
}

impl ComposeRuntime {
    pub fn new(
        repository: impl Into<PathBuf>,
        files: Vec<PathBuf>,
        profiles: Vec<String>,
        project_name: impl Into<String>,
        remote_services: BTreeSet<String>,
        environment_by_service: BTreeMap<String, BTreeMap<String, String>>,
        global_environment: BTreeMap<String, String>,
    ) -> Self {
        Self {
            repository: repository.into(),
            files,
            profiles,
            project_name: project_name.into(),
            remote_services,
            environment_by_service,
            global_environment,
            active_log_streams: Arc::new(Mutex::new(BTreeSet::new())),
            cleanup_identity: None,
            docker_program: PathBuf::from("docker"),
            image_bindings: Vec::new(),
            start_wait_timeout: None,
        }
    }

    /// Inject digest-pinned image services after the existing transform.
    pub fn with_image_bindings(mut self, bindings: Vec<ImageBindingService>) -> Self {
        self.image_bindings = bindings;
        self
    }

    /// Make a detached start block until every service is running — or healthy,
    /// where a healthcheck is declared — and fail if one dies first.
    ///
    /// This is opt-in rather than the default because `--wait` also fails a
    /// project containing a service that legitimately runs to completion: a
    /// migration or seed one-shot that exits 0 turns a working `up` into
    /// `exited (0)` and exit 1. Repobox-generated projects contain only
    /// long-running published services, so the trade is safe there and unsafe
    /// against a Compose file the user wrote.
    pub fn with_start_wait_timeout(mut self, timeout: Duration) -> Self {
        self.start_wait_timeout = Some(timeout);
        self
    }

    /// Supplies the durable identity+authority fsynced by the lifecycle owner.
    pub fn with_cleanup_identity(mut self, identity: RuntimeCleanupIdentity) -> Result<Self> {
        identity.validate()?;
        if identity.driver_kind != "compose"
            || identity.runtime_instance != self.project_name
            || identity.driver_resource_id != self.project_name
        {
            return Err(cleanup_identity_ambiguous(
                "Compose cleanup identity does not match this exact project",
            ));
        }
        self.cleanup_identity = Some(Arc::new(identity));
        Ok(self)
    }

    /// Overrides the Docker executable, primarily for hermetic runtime adapters.
    pub fn with_docker_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.docker_program = program.into();
        self
    }

    async fn transformed_project(
        &self,
        global_environment: &BTreeMap<String, String>,
    ) -> Result<ComposeProject> {
        let mut interpolation_environment = self.global_environment.clone();
        interpolation_environment.extend(global_environment.clone());
        let mut project = if self.files.is_empty() {
            if self.image_bindings.is_empty() {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "compose_config_failed",
                    "Compose project has no files and no image bindings",
                )
                .with_suggestion(
                    "Provide a Compose file or inject digest-pinned image bindings before start.",
                ));
            }
            ComposeProject::default()
        } else {
            let absolute_files: Vec<_> = self
                .files
                .iter()
                .map(|path| {
                    if path.is_absolute() {
                        path.clone()
                    } else {
                        self.repository.join(path)
                    }
                })
                .collect();
            transform_project(
                resolve_project(
                    &self.repository,
                    &absolute_files,
                    &self.profiles,
                    &interpolation_environment,
                )
                .await?,
                &self.remote_services,
                &self.environment_by_service,
                &interpolation_environment,
            )?
        };
        apply_image_binding_services(&mut project, self.image_bindings.clone());
        Ok(project)
    }

    async fn transformed_yaml(
        &self,
        global_environment: &BTreeMap<String, String>,
        unresolved_interpolation: UnresolvedInterpolation,
        managed_start: bool,
    ) -> Result<String> {
        let mut project = self.transformed_project(global_environment).await?;
        if managed_start {
            let identity = self.cleanup_identity.as_ref().ok_or_else(|| {
                cleanup_identity_ambiguous("managed Compose start requires a durable identity")
            })?;
            let prepared = prepare_managed_project(&mut project, identity, &self.project_name)?;
            let durable = identity.authority.as_ref().ok_or_else(|| {
                cleanup_identity_ambiguous("durable Compose cleanup authority is missing")
            })?;
            if &prepared != durable {
                return Err(cleanup_identity_ambiguous(
                    "durable Compose cleanup authority does not match the transformed project",
                ));
            }
        }
        let yaml = serde_yaml_ng::to_string(&project).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_transform_failed",
                error.to_string(),
            )
        })?;
        Ok(finalize_transformed_yaml(yaml, unresolved_interpolation))
    }

    /// Prepares the secret-free authority that the lifecycle owner must durably fsync.
    pub async fn prepare_cleanup_identity(
        &self,
        mut identity: RuntimeCleanupIdentity,
        environment: &BTreeMap<String, String>,
    ) -> Result<RuntimeCleanupIdentity> {
        identity.validate()?;
        if identity.driver_kind != "compose"
            || identity.runtime_instance != self.project_name
            || identity.driver_resource_id != self.project_name
        {
            return Err(cleanup_identity_ambiguous(
                "Compose cleanup identity does not match this exact project",
            ));
        }
        if identity.authority.is_some() {
            return Err(cleanup_identity_ambiguous(
                "cleanup authority must be prepared exactly once before start",
            ));
        }
        let mut project = self.transformed_project(environment).await?;
        identity.authority = Some(prepare_managed_project(
            &mut project,
            &identity,
            &self.project_name,
        )?);
        Ok(identity)
    }

    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    async fn spawn_log_child(
        &self,
        service: Option<&str>,
        follow: bool,
        tail: usize,
    ) -> Result<tokio::process::Child> {
        let yaml = self
            .transformed_yaml(
                &BTreeMap::new(),
                UnresolvedInterpolation::PreserveForLifecycle,
                false,
            )
            .await?;
        let mut command = Command::new(&self.docker_program);
        command.current_dir(&self.repository).arg("compose");
        self.add_profiles(&mut command);
        command
            .args(["-p", &self.project_name, "-f", "-", "logs", "--no-color"])
            .arg(format!("--tail={tail}"));
        if follow {
            command.arg("--follow");
        }
        if let Some(service) = service {
            command.arg(service);
        }
        command
            .envs(&self.global_environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_failed",
                format!("could not start Docker Compose logs: {error}"),
            )
        })?;
        let mut stdin = child.stdin.take().expect("piped stdin is available");
        stdin.write_all(yaml.as_bytes()).await.map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_failed",
                format!("could not send the transformed project to Docker Compose logs: {error}"),
            )
        })?;
        drop(stdin);
        Ok(child)
    }

    fn reserve_log_stream(&self, options: &RuntimeLogOptions) -> Result<LogStreamReservation> {
        let mut active = self.active_log_streams.lock().map_err(|_| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_state_unavailable",
                "Docker Compose log-stream state is unavailable",
            )
            .with_suggestion("Retry the log request after the current Repobox process exits.")
        })?;
        if !active.insert(options.clone()) {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_logs_already_active",
                "an identical Docker Compose log stream is already active",
            )
            .with_suggestion(
                "Wait for or cancel the active log stream before requesting the same service, follow, and tail options again.",
            ));
        }
        Ok(LogStreamReservation {
            active: Arc::clone(&self.active_log_streams),
            options: Some(options.clone()),
        })
    }

    async fn compose_with_stdin(
        &self,
        args: &[&str],
        environment: &BTreeMap<String, String>,
        stdio_policy: ComposeStdio,
        error_code: &'static str,
        unresolved_interpolation: UnresolvedInterpolation,
        managed_start: bool,
    ) -> Result<ComposeExecution> {
        let yaml = self
            .transformed_yaml(environment, unresolved_interpolation, managed_start)
            .await?;
        let mut command = Command::new(&self.docker_program);
        command.current_dir(&self.repository).arg("compose");
        self.add_profiles(&mut command);
        command
            .args(["-p", &self.project_name, "-f", "-"])
            .args(args)
            .envs(&self.global_environment)
            .envs(environment)
            .stdin(Stdio::piped());
        match stdio_policy {
            ComposeStdio::Inherit => {
                command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
            }
            ComposeStdio::Null => {
                command.stdout(Stdio::null()).stderr(Stdio::null());
            }
            ComposeStdio::Capture => {
                command.stdout(Stdio::piped()).stderr(Stdio::piped());
            }
        }
        let mut child = command.spawn().map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                error_code,
                format!("could not start Docker Compose: {error}"),
            )
        })?;
        let mut stdin = child.stdin.take().expect("piped stdin is available");
        stdin.write_all(yaml.as_bytes()).await.map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                error_code,
                format!("could not send the transformed project to Docker Compose: {error}"),
            )
        })?;
        drop(stdin);
        match stdio_policy {
            ComposeStdio::Capture => child
                .wait_with_output()
                .await
                .map(ComposeExecution::Output)
                .map_err(|error| {
                    RepoboxError::new(
                        ErrorKind::Runtime,
                        error_code,
                        format!("could not wait for Docker Compose: {error}"),
                    )
                }),
            ComposeStdio::Inherit | ComposeStdio::Null => child
                .wait()
                .await
                .map(ComposeExecution::Status)
                .map_err(|error| {
                    RepoboxError::new(
                        ErrorKind::Runtime,
                        error_code,
                        format!("could not wait for Docker Compose: {error}"),
                    )
                }),
        }
    }

    pub async fn start_quiet(&self, environment: &BTreeMap<String, String>) -> Result<()> {
        self.start_internal(environment, true, true).await
    }

    pub async fn stop_quiet(&self) -> Result<()> {
        self.stop_internal(true).await
    }

    pub async fn restart_quiet(&self, service: Option<&str>) -> Result<()> {
        self.restart_internal(service, true).await
    }

    async fn start_internal(
        &self,
        environment: &BTreeMap<String, String>,
        detach: bool,
        quiet: bool,
    ) -> Result<()> {
        if let Some(identity) = &self.cleanup_identity {
            let snapshot = self.inspect_cleanup_resources(None).await?;
            classify_snapshot(identity, snapshot)?;
        }
        let managed = self.cleanup_identity.is_some();
        let mut args = if detach && managed {
            vec!["up", "--detach"]
        } else if detach {
            vec!["up", "--detach", "--remove-orphans"]
        } else if managed {
            vec!["up"]
        } else {
            vec!["up", "--remove-orphans"]
        };
        let wait_timeout = self
            .start_wait_timeout
            .map(|timeout| timeout.as_secs().to_string());
        if let Some(wait_timeout) = &wait_timeout
            && detach
        {
            // Without `--wait`, Compose exits 0 the moment it has *created* the
            // containers, so a container that dies during boot is reported as a
            // successful start. `--wait` waits for running, or for healthy where
            // a healthcheck is declared, and exits nonzero if one dies first.
            args.extend(["--wait", "--wait-timeout", wait_timeout.as_str()]);
        }
        let stdio = if quiet {
            ComposeStdio::Null
        } else {
            ComposeStdio::Inherit
        };
        let ComposeExecution::Status(status) = self
            .compose_with_stdin(
                &args,
                environment,
                stdio,
                "compose_start_failed",
                UnresolvedInterpolation::Reject,
                managed,
            )
            .await?
        else {
            unreachable!("non-capturing Compose execution returns an exit status")
        };
        if status.success() {
            Ok(())
        } else {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_runtime_failed",
                format!("Docker Compose exited with {status}"),
            ))
        }
    }

    async fn stop_internal(&self, quiet: bool) -> Result<()> {
        let stdio = if quiet {
            ComposeStdio::Null
        } else {
            ComposeStdio::Inherit
        };
        let ComposeExecution::Status(status) = self
            .compose_with_stdin(
                &["stop"],
                &BTreeMap::new(),
                stdio,
                "compose_stop_failed",
                UnresolvedInterpolation::PreserveForLifecycle,
                false,
            )
            .await?
        else {
            unreachable!("non-capturing Compose execution returns an exit status")
        };
        if status.success() {
            Ok(())
        } else {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_stop_failed",
                format!("Docker Compose exited with {status}"),
            ))
        }
    }

    async fn restart_internal(&self, service: Option<&str>, quiet: bool) -> Result<()> {
        let mut args = vec!["restart"];
        if let Some(service) = service {
            args.push(service);
        }
        let stdio = if quiet {
            ComposeStdio::Null
        } else {
            ComposeStdio::Inherit
        };
        let ComposeExecution::Status(status) = self
            .compose_with_stdin(
                &args,
                &BTreeMap::new(),
                stdio,
                "compose_restart_failed",
                UnresolvedInterpolation::PreserveForLifecycle,
                false,
            )
            .await?
        else {
            unreachable!("non-capturing Compose execution returns an exit status")
        };
        if status.success() {
            Ok(())
        } else {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_restart_failed",
                format!("Docker Compose exited with {status}"),
            ))
        }
    }

    fn add_profiles(&self, command: &mut Command) {
        for profile in &self.profiles {
            command.arg("--profile").arg(profile);
        }
    }

    async fn docker_output(
        &self,
        args: &[String],
        code: &'static str,
        cancellation: Option<&OperationCancellation>,
    ) -> Result<Output> {
        let mut command = Command::new(&self.docker_program);
        command
            .current_dir(&self.repository)
            .args(args)
            .envs(&self.global_environment)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|_| {
            bounded_docker_error(code, "could not spawn the bounded Docker command")
        })?;
        let stdout = child
            .stdout
            .take()
            .expect("piped Docker stdout is available");
        let stderr = child
            .stderr
            .take()
            .expect("piped Docker stderr is available");
        let outcome = {
            let capture = async {
                tokio::try_join!(
                    async { child.wait().await.map_err(|_| DockerCaptureError::Io) },
                    read_capped_docker_output(stdout),
                    read_capped_docker_output(stderr),
                )
            };
            tokio::pin!(capture);
            if let Some(cancellation) = cancellation {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => DockerCaptureOutcome::Cancelled,
                    result = tokio::time::timeout(DOCKER_COMMAND_TIMEOUT, &mut capture) => {
                        match result {
                            Ok(result) => DockerCaptureOutcome::Complete(result),
                            Err(_) => DockerCaptureOutcome::TimedOut,
                        }
                    }
                }
            } else {
                match tokio::time::timeout(DOCKER_COMMAND_TIMEOUT, &mut capture).await {
                    Ok(result) => DockerCaptureOutcome::Complete(result),
                    Err(_) => DockerCaptureOutcome::TimedOut,
                }
            }
        };
        let (status, stdout, stderr) = match outcome {
            DockerCaptureOutcome::Complete(Ok(output)) => output,
            DockerCaptureOutcome::Complete(Err(DockerCaptureError::LimitExceeded)) => {
                terminate_and_reap_docker(&mut child, code).await?;
                return Err(bounded_docker_error(
                    code,
                    "Docker output exceeded the bounded capture limit; diagnostics were redacted",
                ));
            }
            DockerCaptureOutcome::Complete(Err(DockerCaptureError::Io)) => {
                terminate_and_reap_docker(&mut child, code).await?;
                return Err(bounded_docker_error(
                    code,
                    "Docker output could not be captured safely; diagnostics were redacted",
                ));
            }
            DockerCaptureOutcome::Cancelled => {
                terminate_and_reap_docker(&mut child, code).await?;
                return Err(repobox_process::operation_interrupted());
            }
            DockerCaptureOutcome::TimedOut => {
                terminate_and_reap_docker(&mut child, code).await?;
                return Err(bounded_docker_error(
                    code,
                    "Docker command timed out and was reaped; diagnostics were redacted",
                ));
            }
        };
        let output = Output {
            status,
            stdout,
            stderr,
        };
        if !output.status.success() {
            return Err(bounded_docker_error(
                code,
                "bounded Docker command failed; diagnostics were redacted",
            ));
        }
        Ok(output)
    }

    async fn list_resource_ids(
        &self,
        kind: RuntimeResourceKind,
        cancellation: Option<&OperationCancellation>,
    ) -> Result<Vec<String>> {
        let noun = match kind {
            RuntimeResourceKind::Container => "container",
            RuntimeResourceKind::Volume => "volume",
            RuntimeResourceKind::Network => "network",
        };
        let mut args = vec![noun.to_owned(), "ls".to_owned()];
        if matches!(kind, RuntimeResourceKind::Container) {
            args.push("--all".to_owned());
        }
        args.extend([
            "--filter".to_owned(),
            format!("label=com.docker.compose.project={}", self.project_name),
            "--format".to_owned(),
            if matches!(kind, RuntimeResourceKind::Volume) {
                "{{.Name}}".to_owned()
            } else {
                "{{.ID}}".to_owned()
            },
        ]);
        let output = self
            .docker_output(&args, "compose_cleanup_identity_ambiguous", cancellation)
            .await?;
        let mut identifiers = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        identifiers.sort();
        if identifiers.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(cleanup_identity_ambiguous(
                "Docker returned duplicate same-project resource identities",
            ));
        }
        Ok(identifiers)
    }

    async fn inspect_resource(
        &self,
        kind: RuntimeResourceKind,
        identifier: &str,
        cancellation: Option<&OperationCancellation>,
    ) -> Result<DockerResource> {
        let noun = match kind {
            RuntimeResourceKind::Container => "container",
            RuntimeResourceKind::Volume => "volume",
            RuntimeResourceKind::Network => "network",
        };
        let args = vec![noun.to_owned(), "inspect".to_owned(), identifier.to_owned()];
        let output = self
            .docker_output(&args, "compose_cleanup_identity_ambiguous", cancellation)
            .await?;
        let values: Vec<Value> = serde_json::from_slice(&output.stdout)
            .map_err(|_| cleanup_identity_ambiguous("Docker inspect returned malformed JSON"))?;
        if values.len() != 1 {
            return Err(cleanup_identity_ambiguous(
                "Docker inspect did not return exactly one resource",
            ));
        }
        parse_inspected_resource(kind, &values[0])
    }

    async fn inspect_cleanup_resources(
        &self,
        cancellation: Option<&OperationCancellation>,
    ) -> Result<CleanupSnapshot> {
        let mut resources = Vec::new();
        for kind in [
            RuntimeResourceKind::Container,
            RuntimeResourceKind::Volume,
            RuntimeResourceKind::Network,
        ] {
            for identifier in self.list_resource_ids(kind, cancellation).await? {
                resources.push(
                    self.inspect_resource(kind, &identifier, cancellation)
                        .await?,
                );
            }
        }
        let attached_container_ids = resources
            .iter()
            .filter(|resource| resource.kind == RuntimeResourceKind::Network)
            .flat_map(|resource| resource.attached_container_ids.iter().cloned())
            .collect::<BTreeSet<_>>();
        for container_id in attached_container_ids {
            if resources.iter().any(|resource| {
                resource.kind == RuntimeResourceKind::Container
                    && resource.immutable_id.as_deref() == Some(&container_id)
            }) {
                continue;
            }
            resources.push(
                self.inspect_resource(RuntimeResourceKind::Container, &container_id, cancellation)
                    .await?,
            );
        }
        let attachments = resources
            .iter()
            .filter(|resource| resource.kind == RuntimeResourceKind::Container)
            .flat_map(|resource| resource.attachments.iter().cloned())
            .collect::<BTreeSet<_>>();
        for (kind, engine_name) in attachments {
            if resources
                .iter()
                .any(|resource| resource.kind == kind && resource.engine_name == engine_name)
            {
                continue;
            }
            let resource = self
                .inspect_resource(kind, &engine_name, cancellation)
                .await?;
            if resource.engine_name != engine_name {
                return Err(cleanup_identity_ambiguous(
                    "attached Docker resource identity changed during inspection",
                ));
            }
            resources.push(resource);
        }
        resources.sort_by(|left, right| {
            (&left.kind, &left.engine_name, &left.immutable_id).cmp(&(
                &right.kind,
                &right.engine_name,
                &right.immutable_id,
            ))
        });
        if resources
            .windows(2)
            .any(|pair| pair[0].kind == pair[1].kind && pair[0].engine_name == pair[1].engine_name)
        {
            return Err(cleanup_identity_ambiguous(
                "Docker returned duplicate resource identities",
            ));
        }
        Ok(CleanupSnapshot { resources })
    }

    async fn remove_immutable(
        &self,
        kind: RuntimeResourceKind,
        immutable_id: &str,
        cancellation: &OperationCancellation,
    ) -> Result<()> {
        cancellation.check()?;
        let noun = match kind {
            RuntimeResourceKind::Container => "container",
            RuntimeResourceKind::Network => "network",
            RuntimeResourceKind::Volume => {
                return Err(cleanup_identity_ambiguous(
                    "Docker volumes have no immutable compare-and-delete authority",
                ));
            }
        };
        let mut args = vec![noun.to_owned(), "rm".to_owned()];
        if matches!(kind, RuntimeResourceKind::Container) {
            args.push("--force".to_owned());
        }
        args.push(immutable_id.to_owned());
        self.docker_output(&args, "compose_cleanup_incomplete", Some(cancellation))
            .await
            .map(|_| ())
    }
}

async fn read_capped_docker_output<R: AsyncRead + Unpin>(
    reader: R,
) -> std::result::Result<Vec<u8>, DockerCaptureError> {
    let mut bytes = Vec::new();
    reader
        .take(DOCKER_OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| DockerCaptureError::Io)?;
    if bytes.len() > DOCKER_OUTPUT_LIMIT {
        return Err(DockerCaptureError::LimitExceeded);
    }
    Ok(bytes)
}

async fn terminate_and_reap_docker(
    child: &mut tokio::process::Child,
    code: &'static str,
) -> Result<()> {
    let kill_result = match child.start_kill() {
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        result => result,
    };
    let reap_result = tokio::time::timeout(DOCKER_REAP_TIMEOUT, child.wait()).await;
    if kill_result.is_err() || !matches!(reap_result, Ok(Ok(_))) {
        return Err(bounded_docker_error(
            code,
            "Docker child could not be terminated and reaped safely; diagnostics were redacted",
        ));
    }
    Ok(())
}

fn bounded_docker_error(code: &'static str, message: &'static str) -> RepoboxError {
    if code == "compose_cleanup_identity_ambiguous" {
        cleanup_identity_ambiguous(message)
    } else {
        cleanup_incomplete(message)
    }
}

const LABEL_MANAGED: &str = "com.neura.repobox.managed";
const LABEL_INVOCATION: &str = "com.neura.repobox.invocation";
const LABEL_INSTANCE: &str = "com.neura.repobox.instance";
const LABEL_DRIVER: &str = "com.neura.repobox.driver";
const LABEL_DRIVER_RESOURCE: &str = "com.neura.repobox.driver-resource";

fn ownership_labels(identity: &RuntimeCleanupIdentity) -> BTreeMap<String, String> {
    BTreeMap::from([
        (LABEL_MANAGED.to_owned(), "true".to_owned()),
        (
            LABEL_INVOCATION.to_owned(),
            identity.invocation_id.to_string(),
        ),
        (LABEL_INSTANCE.to_owned(), identity.runtime_instance.clone()),
        (LABEL_DRIVER.to_owned(), identity.driver_kind.clone()),
        (
            LABEL_DRIVER_RESOURCE.to_owned(),
            identity.driver_resource_id.clone(),
        ),
    ])
}

fn prepare_managed_project(
    project: &mut ComposeProject,
    identity: &RuntimeCleanupIdentity,
    project_name: &str,
) -> Result<RuntimeCleanupAuthority> {
    reject_anonymous_volumes(project)?;
    let labels = ownership_labels(identity);
    for service in project.services.values_mut() {
        merge_reserved_labels(&mut service.extra, &labels)?;
    }
    ensure_default_network(project);

    let mut externals = Vec::new();
    let mut resources = Vec::new();
    for (field, kind) in [
        ("volumes", RuntimeResourceKind::Volume),
        ("networks", RuntimeResourceKind::Network),
    ] {
        let Some(Value::Object(definitions)) = project.extra.get_mut(field) else {
            continue;
        };
        for (logical_name, definition) in definitions {
            let definition = normalize_resource_definition(definition)?;
            let external = resource_is_external(definition);
            let engine_name = resource_engine_name(definition).unwrap_or_else(|| {
                if external {
                    logical_name.clone()
                } else {
                    format!("{project_name}_{logical_name}")
                }
            });
            if external {
                externals.push(RuntimeDeclaredExternal {
                    kind,
                    engine_name: engine_name.clone(),
                });
            } else {
                merge_reserved_resource_labels(definition, &labels)?;
            }
            resources.push(serde_json::json!({
                "kind": kind,
                "logical_name": logical_name,
                "engine_name": engine_name,
                "external": external,
                "labels": if external { BTreeMap::new() } else { labels.clone() },
            }));
        }
    }
    externals.sort();
    externals.dedup();

    let services = project
        .services
        .iter()
        .map(|(name, service)| {
            serde_json::json!({
                "name": name,
                "attachments": normalized_service_attachments(service),
                "labels": labels,
            })
        })
        .collect::<Vec<_>>();
    resources.sort_by_key(ToString::to_string);
    let projection = serde_json::json!({
        "services": services,
        "resources": resources,
        "reserved_labels": ownership_labels(identity),
    });
    let canonical = serde_json::to_vec(&projection).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "compose_transform_failed",
            format!("could not encode cleanup ownership projection: {error}"),
        )
    })?;
    let authority = RuntimeCleanupAuthority {
        schema_version: 1,
        declared_externals: externals,
        ownership_projection_sha256: Sha256::digest(canonical).iter().fold(
            String::with_capacity(64),
            |mut digest, byte| {
                write!(digest, "{byte:02x}").expect("writing into a String cannot fail");
                digest
            },
        ),
    };
    authority.validate()?;
    Ok(authority)
}

fn reject_anonymous_volumes(project: &ComposeProject) -> Result<()> {
    for (name, service) in &project.services {
        let Some(Value::Array(mounts)) = service.extra.get("volumes") else {
            continue;
        };
        for mount in mounts {
            let anonymous = match mount {
                Value::String(value) => !value.contains(':') || value.starts_with(':'),
                Value::Object(value) => {
                    value
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("volume")
                        == "volume"
                        && value
                            .get("source")
                            .and_then(Value::as_str)
                            .is_none_or(str::is_empty)
                }
                _ => true,
            };
            if anonymous {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "compose_cleanup_anonymous_volume_unsupported",
                    format!("service `{name}` declares an anonymous volume"),
                )
                .with_suggestion(
                    "Replace the anonymous mount with an explicitly managed or external named volume before start.",
                ));
            }
        }
    }
    Ok(())
}

fn ensure_default_network(project: &mut ComposeProject) {
    let networks = project
        .extra
        .entry("networks".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::default()));
    if let Value::Object(networks) = networks {
        networks
            .entry("default".to_owned())
            .or_insert_with(|| Value::Object(serde_json::Map::default()));
    }
}

fn normalize_resource_definition(value: &mut Value) -> Result<&mut serde_json::Map<String, Value>> {
    if value.is_null() {
        *value = Value::Object(serde_json::Map::default());
    }
    value.as_object_mut().ok_or_else(|| {
        cleanup_identity_ambiguous("Compose resource definition is not an inspectable mapping")
    })
}

fn resource_is_external(value: &serde_json::Map<String, Value>) -> bool {
    matches!(value.get("external"), Some(Value::Bool(true)))
        || matches!(value.get("external"), Some(Value::Object(_)))
}

fn resource_engine_name(value: &serde_json::Map<String, Value>) -> Option<String> {
    value
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("external")
                .and_then(Value::as_object)
                .and_then(|external| external.get("name"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
}

fn merge_reserved_labels(
    extra: &mut BTreeMap<String, Value>,
    required: &BTreeMap<String, String>,
) -> Result<()> {
    let labels = extra
        .entry("labels".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::default()));
    merge_reserved_label_value(labels, required)
}

fn merge_reserved_resource_labels(
    extra: &mut serde_json::Map<String, Value>,
    required: &BTreeMap<String, String>,
) -> Result<()> {
    let labels = extra
        .entry("labels".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::default()));
    merge_reserved_label_value(labels, required)
}

fn merge_reserved_label_value(
    labels: &mut Value,
    required: &BTreeMap<String, String>,
) -> Result<()> {
    if let Value::Array(entries) = labels {
        let mut normalized = serde_json::Map::new();
        for entry in entries.iter().filter_map(Value::as_str) {
            let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
            if key.is_empty()
                || normalized
                    .insert(key.to_owned(), Value::String(value.to_owned()))
                    .is_some()
            {
                return Err(cleanup_identity_ambiguous(
                    "Compose labels contain an invalid or duplicate entry",
                ));
            }
        }
        *labels = Value::Object(normalized);
    }
    let map = labels.as_object_mut().ok_or_else(|| {
        cleanup_identity_ambiguous("reserved Compose labels must use mapping or list syntax")
    })?;
    for (key, value) in required {
        if let Some(existing) = map.get(key)
            && existing.as_str() != Some(value)
        {
            return Err(cleanup_identity_ambiguous(format!(
                "reserved ownership label `{key}` conflicts with durable identity"
            )));
        }
        map.insert(key.clone(), Value::String(value.clone()));
    }
    Ok(())
}

fn normalized_service_attachments(service: &crate::model::ComposeService) -> Vec<Value> {
    let mut attachments = Vec::new();
    if let Some(Value::Array(volumes)) = service.extra.get("volumes") {
        for volume in volumes {
            let source = match volume {
                Value::String(value) => value.split_once(':').map(|(source, _)| source),
                Value::Object(value)
                    if value
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("volume")
                        == "volume" =>
                {
                    value.get("source").and_then(Value::as_str)
                }
                _ => None,
            };
            if let Some(source) = source.filter(|source| !is_bind_source(source)) {
                attachments.push(serde_json::json!({"kind": "volume", "name": source}));
            }
        }
    }
    if let Some(networks) = service.extra.get("networks") {
        match networks {
            Value::Array(values) => attachments.extend(
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|name| serde_json::json!({"kind": "network", "name": name})),
            ),
            Value::Object(values) => attachments.extend(
                values
                    .keys()
                    .map(|name| serde_json::json!({"kind": "network", "name": name})),
            ),
            _ => {}
        }
    } else if !service.extra.contains_key("network_mode") {
        attachments.push(serde_json::json!({"kind": "network", "name": "default"}));
    }
    attachments.sort_by_key(Value::to_string);
    attachments.dedup();
    attachments
}

fn parse_inspected_resource(kind: RuntimeResourceKind, value: &Value) -> Result<DockerResource> {
    let object = value.as_object().ok_or_else(|| {
        cleanup_identity_ambiguous("Docker inspect returned a non-object resource")
    })?;
    let engine_name = match kind {
        RuntimeResourceKind::Container => object
            .get("Name")
            .and_then(Value::as_str)
            .map(|name| name.trim_start_matches('/')),
        RuntimeResourceKind::Volume | RuntimeResourceKind::Network => {
            object.get("Name").and_then(Value::as_str)
        }
    }
    .filter(|name| !name.is_empty())
    .ok_or_else(|| cleanup_identity_ambiguous("Docker inspect omitted the resource name"))?
    .to_owned();
    let immutable_id = match kind {
        RuntimeResourceKind::Container | RuntimeResourceKind::Network => Some(
            object
                .get("Id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    cleanup_identity_ambiguous("Docker inspect omitted the immutable resource ID")
                })?
                .to_owned(),
        ),
        RuntimeResourceKind::Volume => None,
    };
    let label_value = match kind {
        RuntimeResourceKind::Container => object
            .get("Config")
            .and_then(Value::as_object)
            .and_then(|config| config.get("Labels")),
        RuntimeResourceKind::Volume | RuntimeResourceKind::Network => object.get("Labels"),
    };
    let labels = parse_inspected_labels(label_value)?;
    let mut attachments = Vec::new();
    let mut attached_container_ids = Vec::new();
    if kind == RuntimeResourceKind::Container {
        let mounts = object
            .get("Mounts")
            .and_then(Value::as_array)
            .ok_or_else(|| cleanup_identity_ambiguous("Docker inspect omitted container mounts"))?;
        for mount in mounts {
            let mount = mount.as_object().ok_or_else(|| {
                cleanup_identity_ambiguous("Docker inspect returned an invalid container mount")
            })?;
            match mount.get("Type").and_then(Value::as_str) {
                Some("bind" | "tmpfs") => {}
                Some("volume") => {
                    let name = mount
                        .get("Name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| {
                            cleanup_identity_ambiguous(
                                "Docker inspect omitted an attached volume name",
                            )
                        })?;
                    attachments.push((RuntimeResourceKind::Volume, name.to_owned()));
                }
                _ => {
                    return Err(cleanup_identity_ambiguous(
                        "Docker inspect returned an unclassifiable container mount",
                    ));
                }
            }
        }
        let networks = object
            .get("NetworkSettings")
            .and_then(Value::as_object)
            .and_then(|settings| settings.get("Networks"))
            .and_then(Value::as_object)
            .ok_or_else(|| {
                cleanup_identity_ambiguous("Docker inspect omitted container networks")
            })?;
        attachments.extend(
            networks
                .keys()
                .map(|name| (RuntimeResourceKind::Network, name.clone())),
        );
        attachments.sort();
        attachments.dedup();
    } else if kind == RuntimeResourceKind::Network {
        let containers = object
            .get("Containers")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                cleanup_identity_ambiguous("Docker inspect omitted attached network containers")
            })?;
        attached_container_ids.extend(containers.keys().cloned());
        attached_container_ids.sort();
        attached_container_ids.dedup();
    }
    Ok(DockerResource {
        kind,
        engine_name,
        immutable_id,
        labels,
        attachments,
        attached_container_ids,
    })
}

fn parse_inspected_labels(value: Option<&Value>) -> Result<BTreeMap<String, String>> {
    match value {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(labels)) => labels
            .iter()
            .map(|(key, value)| {
                value
                    .as_str()
                    .map(|value| (key.clone(), value.to_owned()))
                    .ok_or_else(|| {
                        cleanup_identity_ambiguous(
                            "Docker inspect returned a non-string resource label",
                        )
                    })
            })
            .collect(),
        Some(_) => Err(cleanup_identity_ambiguous(
            "Docker inspect returned invalid resource labels",
        )),
    }
}

fn identity_matches_resource(identity: &RuntimeCleanupIdentity, resource: &DockerResource) -> bool {
    ownership_labels(identity)
        .iter()
        .all(|(key, value)| resource.labels.get(key) == Some(value))
}

fn durable_external(authority: &RuntimeCleanupAuthority, resource: &DockerResource) -> bool {
    authority
        .declared_externals
        .binary_search(&RuntimeDeclaredExternal {
            kind: resource.kind,
            engine_name: resource.engine_name.clone(),
        })
        .is_ok()
}

fn validate_compose_identity(identity: &RuntimeCleanupIdentity, project_name: &str) -> Result<()> {
    identity.validate()?;
    if identity.driver_kind != "compose"
        || identity.runtime_instance != project_name
        || identity.driver_resource_id != project_name
        || identity.authority.is_none()
    {
        return Err(cleanup_identity_ambiguous(
            "Compose cleanup identity does not match this exact project and durable authority",
        ));
    }
    Ok(())
}

fn classify_snapshot(
    identity: &RuntimeCleanupIdentity,
    snapshot: CleanupSnapshot,
) -> Result<ClassifiedCleanup> {
    validate_compose_identity(identity, &identity.driver_resource_id)?;
    let authority = identity.authority.as_ref().expect("validated authority");
    let mut classified = ClassifiedCleanup {
        containers: Vec::new(),
        networks: Vec::new(),
        volumes: Vec::new(),
        externals: Vec::new(),
    };
    for resource in snapshot.resources {
        if durable_external(authority, &resource) {
            classified.externals.push(resource);
            continue;
        }
        if !identity_matches_resource(identity, &resource) {
            return Err(cleanup_identity_ambiguous(format!(
                "same-project {} `{}` does not carry the complete durable ownership tuple",
                resource_kind_name(resource.kind),
                resource.engine_name
            )));
        }
        match resource.kind {
            RuntimeResourceKind::Container => classified.containers.push(resource),
            RuntimeResourceKind::Network => classified.networks.push(resource),
            RuntimeResourceKind::Volume => classified.volumes.push(resource),
        }
    }
    Ok(classified)
}

fn resource_kind_name(kind: RuntimeResourceKind) -> &'static str {
    match kind {
        RuntimeResourceKind::Container => "container",
        RuntimeResourceKind::Volume => "volume",
        RuntimeResourceKind::Network => "network",
    }
}

fn report_resource(
    resource: &DockerResource,
    disposition: RuntimeResourceDisposition,
    reason: Option<&str>,
) -> RuntimeOwnedResource {
    RuntimeOwnedResource {
        kind: resource.kind,
        engine_name: resource.engine_name.clone(),
        immutable_id: resource.immutable_id.clone(),
        disposition,
        reason: reason.map(str::to_owned),
    }
}

fn normalize_report(report: &mut RuntimeCleanupReport) {
    for resources in [
        &mut report.deleted,
        &mut report.preserved,
        &mut report.remaining,
    ] {
        resources.sort_by(|left, right| {
            (
                left.kind,
                &left.engine_name,
                &left.immutable_id,
                left.disposition,
            )
                .cmp(&(
                    right.kind,
                    &right.engine_name,
                    &right.immutable_id,
                    right.disposition,
                ))
        });
        resources.dedup_by(|left, right| {
            left.kind == right.kind
                && left.engine_name == right.engine_name
                && left.immutable_id == right.immutable_id
                && left.disposition == right.disposition
        });
    }
}

fn reconcile_cleanup_report(
    identity: &RuntimeCleanupIdentity,
    original: &ClassifiedCleanup,
    post: CleanupSnapshot,
) -> RuntimeCleanupReport {
    let authority = identity.authority.as_ref().expect("validated authority");
    let post_keys = post
        .resources
        .iter()
        .map(|resource| {
            (
                resource.kind,
                resource.immutable_id.clone(),
                resource.engine_name.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    let original_keys = original
        .containers
        .iter()
        .chain(&original.networks)
        .chain(&original.volumes)
        .chain(&original.externals)
        .map(|resource| {
            (
                resource.kind,
                resource.immutable_id.clone(),
                resource.engine_name.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    let mut report = RuntimeCleanupReport::default();
    for resource in original.containers.iter().chain(&original.networks) {
        let key = (
            resource.kind,
            resource.immutable_id.clone(),
            resource.engine_name.clone(),
        );
        if post_keys.contains(&key) {
            report.remaining.push(report_resource(
                resource,
                RuntimeResourceDisposition::Owned,
                Some("exact immutable resource remains after cleanup"),
            ));
        } else {
            report.deleted.push(report_resource(
                resource,
                RuntimeResourceDisposition::Owned,
                Some("exact immutable resource is absent after cleanup"),
            ));
        }
    }
    for resource in &original.volumes {
        let entry = report_resource(
            resource,
            RuntimeResourceDisposition::Owned,
            Some("Docker volumes have no immutable compare-and-delete authority; remove manually"),
        );
        report.preserved.push(entry.clone());
        report.remaining.push(entry);
    }
    for resource in &original.externals {
        report.preserved.push(report_resource(
            resource,
            RuntimeResourceDisposition::NonOwned,
            Some("durable declared external resource"),
        ));
    }
    for resource in post.resources {
        let key = (
            resource.kind,
            resource.immutable_id.clone(),
            resource.engine_name.clone(),
        );
        if original_keys.contains(&key) {
            continue;
        }
        if durable_external(authority, &resource) {
            report.preserved.push(report_resource(
                &resource,
                RuntimeResourceDisposition::NonOwned,
                Some("durable declared external resource observed after snapshot"),
            ));
        } else if identity_matches_resource(identity, &resource) {
            let entry = report_resource(
                &resource,
                RuntimeResourceDisposition::Owned,
                Some("exact-owned resource appeared after the immutable cleanup snapshot"),
            );
            report.preserved.push(entry.clone());
            report.remaining.push(entry);
        } else {
            report.preserved.push(report_resource(
                &resource,
                RuntimeResourceDisposition::NonOwned,
                Some("foreign resource appeared after the immutable cleanup snapshot"),
            ));
        }
    }
    normalize_report(&mut report);
    report
}

fn cleanup_incomplete(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "compose_cleanup_incomplete",
        message,
    )
    .with_suggestion(
        "Retain the cleanup state and report; retry the same durable identity after inspection or perform the reported manual volume cleanup.",
    )
}

fn is_bind_source(source: &str) -> bool {
    source.starts_with('/')
        || source.starts_with("./")
        || source.starts_with("../")
        || source.starts_with('~')
        || source.contains('\\')
}

fn finalize_transformed_yaml(
    yaml: String,
    unresolved_interpolation: UnresolvedInterpolation,
) -> String {
    if matches!(
        unresolved_interpolation,
        UnresolvedInterpolation::PreserveForLifecycle
    ) {
        escape_compose_interpolation(&yaml)
    } else {
        yaml
    }
}

fn escape_compose_interpolation(yaml: &str) -> String {
    // `docker compose config` escapes resolved literal dollars as `$$`, while the
    // `--no-interpolate` fallback leaves unresolved expressions as a single `$`.
    // The transformed model is parsed by Compose once more, so escape only those
    // unresolved single dollars and preserve already escaped pairs byte-for-byte.
    let mut escaped = String::with_capacity(yaml.len());
    let mut characters = yaml.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '$' {
            escaped.push(character);
            continue;
        }
        escaped.push('$');
        if characters.peek() == Some(&'$') {
            escaped.push(characters.next().expect("peeked dollar is available"));
        } else {
            escaped.push('$');
        }
    }
    escaped
}

/// A digest-pinned image binding injected alongside `transform_project`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageBindingService {
    pub name: String,
    pub registry: String,
    pub repository: String,
    pub digest: String,
    pub environment: BTreeMap<String, String>,
    pub published_port: Option<u16>,
}

impl ImageBindingService {
    /// Compose `image:` value with no `build:` key.
    pub fn image_reference(&self) -> String {
        format!(
            "{}/{}@{}",
            self.registry.trim(),
            self.repository.trim(),
            self.digest.trim()
        )
    }
}

/// Add image-mode services next to an already-transformed Compose project.
///
/// Existing `transform_project` remote/env semantics stay unchanged. Image
/// services carry `image: registry/repository@digest` and never a `build` key.
pub fn apply_image_binding_services(
    project: &mut ComposeProject,
    bindings: impl IntoIterator<Item = ImageBindingService>,
) {
    for binding in bindings {
        let mut service = ComposeService {
            image: Some(binding.image_reference()),
            extra: BTreeMap::new(),
            ..ComposeService::default()
        };
        for (key, value) in binding.environment {
            service.environment.insert(key, value);
        }
        if let Some(port) = binding.published_port {
            service.extra.insert(
                "ports".to_owned(),
                serde_json::json!([format!("{port}:{port}")]),
            );
        }
        project.services.insert(binding.name, service);
    }
}

fn transform_project(
    mut project: ComposeProject,
    remote_services: &BTreeSet<String>,
    environment_by_service: &BTreeMap<String, BTreeMap<String, String>>,
    global_environment: &BTreeMap<String, String>,
) -> Result<ComposeProject> {
    for remote in remote_services {
        project.services.remove(remote);
    }
    for (name, service) in &mut project.services {
        service.remove_dependencies(remote_services);
        if let Some(environment) = environment_by_service.get(name) {
            for (key, source_key) in environment {
                if let Some(value) = global_environment.get(source_key) {
                    service.environment.insert(key.clone(), value.clone());
                }
            }
        }
    }

    let mut offenders = Vec::new();
    for (service_name, service) in &project.services {
        for field in ["links", "network_mode", "volumes_from"] {
            let Some(value) = service.extra.get(field) else {
                continue;
            };
            for (reference, target) in compose_service_references(field, value) {
                if remote_services.contains(target) {
                    offenders.push((service_name.as_str(), field, reference));
                }
            }
        }
    }
    offenders.sort_unstable();
    if !offenders.is_empty() {
        let details = offenders
            .iter()
            .map(|(service, field, reference)| format!("{service}.{field}={reference:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "compose_pinned_service_reference_unsupported",
            format!("Compose services reference removed services: {details}"),
        )
        .with_suggestion(
            "remove each links/network_mode/volumes_from reference or stop pinning its target service",
        ));
    }

    Ok(project)
}

fn compose_service_references<'a>(
    field: &str,
    value: &'a serde_json::Value,
) -> Vec<(&'a str, &'a str)> {
    match field {
        "links" => string_list(value)
            .filter_map(|reference| {
                let target = reference
                    .split_once(':')
                    .map_or(reference, |(name, _)| name);
                (!target.is_empty()).then_some((reference, target))
            })
            .collect(),
        "network_mode" => value
            .as_str()
            .and_then(|reference| {
                reference
                    .strip_prefix("service:")
                    .filter(|target| !target.is_empty())
                    .map(|target| (reference, target))
            })
            .into_iter()
            .collect(),
        "volumes_from" => string_list(value)
            .filter_map(|reference| {
                if reference.starts_with("container:") {
                    return None;
                }
                let target = reference
                    .split_once(':')
                    .map_or(reference, |(name, _)| name);
                (!target.is_empty()).then_some((reference, target))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn string_list(value: &serde_json::Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
}

#[async_trait]
impl RuntimeDriver for ComposeRuntime {
    fn name(&self) -> &'static str {
        "compose"
    }

    fn instance(&self) -> &str {
        &self.project_name
    }

    async fn detect(&self, repository: &Path) -> Result<RuntimeDetection> {
        if self.files.is_empty() {
            detect_repository(repository).await
        } else {
            detect_configuration(
                repository,
                &self.files,
                &self.profiles,
                &self.global_environment,
            )
            .await
        }
    }

    async fn status(&self) -> Result<RuntimeStatus> {
        let ComposeExecution::Output(output) = self
            .compose_with_stdin(
                &["ps", "--format", "json", "--all"],
                &BTreeMap::new(),
                ComposeStdio::Capture,
                "compose_runtime_failed",
                UnresolvedInterpolation::PreserveForLifecycle,
                false,
            )
            .await?
        else {
            unreachable!("capturing Compose execution returns output")
        };
        if !output.status.success() {
            return Ok(RuntimeStatus {
                running: false,
                services: vec![],
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut services = vec![];
        let values = parse_status_values(&stdout)?;
        for value in values {
            services.push(RuntimeServiceStatus {
                name: value
                    .get("Service")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                state: value
                    .get("State")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
                health: value
                    .get("Health")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                instance: Some(self.project_name.clone()),
            });
        }
        Ok(RuntimeStatus {
            running: services.iter().any(|service| service.state == "running"),
            services,
        })
    }

    async fn start(&self, environment: &BTreeMap<String, String>, detach: bool) -> Result<()> {
        self.start_internal(environment, detach, false).await
    }

    async fn stop(&self) -> Result<()> {
        self.stop_internal(false).await
    }

    async fn restart(&self, service: Option<&str>) -> Result<()> {
        self.restart_internal(service, false).await
    }
}

#[async_trait]
impl RuntimeLogDriver for ComposeRuntime {
    async fn take_log_stream(&self, options: &RuntimeLogOptions) -> Result<RuntimeLogStream> {
        let reservation = self.reserve_log_stream(options)?;
        let child = self
            .spawn_log_child(options.service.as_deref(), options.follow, options.tail)
            .await?;
        let stream = RuntimeLogStream::new(
            child,
            RuntimeChildControl::Immediate,
            true,
            "docker",
            "compose_logs_failed",
            "Docker Compose logs",
        )
        .await?;
        Ok(stream.with_release_on_drop(move || drop(reservation)))
    }
}

#[async_trait]
impl RuntimeCleanupDriver for ComposeRuntime {
    async fn cleanup(
        &self,
        identity: &RuntimeCleanupIdentity,
        cancellation: &OperationCancellation,
    ) -> std::result::Result<RuntimeCleanupReport, RuntimeCleanupFailure> {
        let empty_failure = |error| RuntimeCleanupFailure {
            error,
            report: RuntimeCleanupReport::default(),
        };
        validate_compose_identity(identity, &self.project_name).map_err(empty_failure)?;
        let initial_snapshot = self
            .inspect_cleanup_resources(Some(cancellation))
            .await
            .map_err(empty_failure)?;
        let original = classify_snapshot(identity, initial_snapshot).map_err(empty_failure)?;

        let mut operation_error = cancellation.check().err();
        if operation_error.is_none() {
            for resource in original.containers.iter().chain(&original.networks) {
                let immutable_id = resource
                    .immutable_id
                    .as_deref()
                    .expect("classified container/network has immutable ID");
                if let Err(error) = self
                    .remove_immutable(resource.kind, immutable_id, cancellation)
                    .await
                {
                    operation_error = Some(error);
                    break;
                }
            }
        }

        let post_snapshot = match self.inspect_cleanup_resources(None).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let mut report = RuntimeCleanupReport::default();
                for resource in original
                    .containers
                    .iter()
                    .chain(&original.networks)
                    .chain(&original.volumes)
                {
                    report.remaining.push(report_resource(
                        resource,
                        RuntimeResourceDisposition::Owned,
                        Some("post-cleanup inspection failed; exact absence is unproven"),
                    ));
                }
                for resource in &original.externals {
                    report.preserved.push(report_resource(
                        resource,
                        RuntimeResourceDisposition::NonOwned,
                        Some("durable declared external resource"),
                    ));
                }
                normalize_report(&mut report);
                return Err(RuntimeCleanupFailure { error, report });
            }
        };
        let report = reconcile_cleanup_report(identity, &original, post_snapshot);
        if let Err(error) = report.validate() {
            return Err(RuntimeCleanupFailure { error, report });
        }
        if !report.remaining.is_empty() {
            let message = operation_error.map_or_else(
                || "exact-owned Docker resources remain after bounded cleanup".to_owned(),
                |error| {
                    format!(
                        "bounded Docker cleanup was interrupted or failed: {}",
                        error.code
                    )
                },
            );
            return Err(RuntimeCleanupFailure {
                error: cleanup_incomplete(message),
                report,
            });
        }
        if let Some(error) = operation_error {
            // A lost/nonzero response is harmless only when re-inspection proves the exact owned
            // set absent. Preserve the stable diagnostic in the report-free success boundary.
            if error.code == "operation_interrupted" {
                return Err(RuntimeCleanupFailure { error, report });
            }
        }
        Ok(report)
    }
}

fn parse_status_values(stdout: &str) -> Result<Vec<serde_json::Value>> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Array(values)) => Ok(values),
        Ok(value @ serde_json::Value::Object(_)) => Ok(vec![value]),
        Ok(_) => Ok(vec![]),
        Err(_) => trimmed
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).map_err(|error| {
                    RepoboxError::new(
                        ErrorKind::Runtime,
                        "compose_status_invalid",
                        format!("invalid Docker Compose status JSON: {error}"),
                    )
                })
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ComposeEnvironment, ComposeService};

    #[test]
    fn compose_log_stream_policy_rejects_only_concurrent_identical_requests() {
        let runtime = ComposeRuntime::new(
            ".",
            Vec::new(),
            Vec::new(),
            "rbx-test",
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let options = RuntimeLogOptions {
            service: Some("api".to_owned()),
            follow: true,
            tail: 200,
        };

        let release = runtime.reserve_log_stream(&options).unwrap();
        let Err(error) = runtime.reserve_log_stream(&options) else {
            panic!("identical concurrent stream must be rejected");
        };
        assert_eq!(error.code, "compose_logs_already_active");
        assert!(error.suggestion.is_some());

        let distinct = RuntimeLogOptions {
            service: Some("worker".to_owned()),
            ..options.clone()
        };
        let release_distinct = runtime.reserve_log_stream(&distinct).unwrap();
        drop(release_distinct);
        drop(release);
        assert!(runtime.reserve_log_stream(&options).is_ok());
    }

    #[tokio::test]
    async fn cancelled_log_spawn_releases_reservation_for_retry() {
        let runtime = ComposeRuntime::new(
            ".",
            Vec::new(),
            Vec::new(),
            "rbx-test",
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        let options = RuntimeLogOptions {
            service: Some("api".to_owned()),
            follow: true,
            tail: 200,
        };
        let task_runtime = runtime.clone();
        let task_options = options.clone();
        let (reserved, reserved_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _reservation = task_runtime.reserve_log_stream(&task_options).unwrap();
            reserved.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        reserved_rx.await.unwrap();
        let Err(error) = runtime.reserve_log_stream(&options) else {
            panic!("the pending request must hold its reservation");
        };
        assert_eq!(error.code, "compose_logs_already_active");

        task.abort();
        let error = task.await.unwrap_err();
        assert!(error.is_cancelled());
        assert!(runtime.reserve_log_stream(&options).is_ok());
    }

    #[test]
    fn compose_runtime_uses_project_name_as_instance_identity() {
        let runtime = ComposeRuntime::new(
            ".",
            Vec::new(),
            Vec::new(),
            "rbx-test",
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        assert_eq!(runtime.instance(), "rbx-test");
    }

    #[test]
    fn image_binding_emits_digest_pinned_service() {
        let mut project = ComposeProject::default();
        project.services.insert(
            "api".to_owned(),
            ComposeService {
                image: Some("node:24".to_owned()),
                extra: BTreeMap::from([("build".to_owned(), serde_json::json!({"context": "."}))]),
                ..ComposeService::default()
            },
        );
        apply_image_binding_services(
            &mut project,
            [ImageBindingService {
                name: "web".to_owned(),
                registry: "ghcr.io".to_owned(),
                repository: "platform/web".to_owned(),
                digest: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .to_owned(),
                environment: BTreeMap::from([("NODE_ENV".to_owned(), "production".to_owned())]),
                published_port: Some(3517),
            }],
        );

        let web = project.services.get("web").expect("image service");
        assert_eq!(
            web.image.as_deref(),
            Some(
                "ghcr.io/platform/web@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            )
        );
        assert!(!web.extra.contains_key("build"));
        assert_eq!(
            web.environment.as_map().get("NODE_ENV").map(String::as_str),
            Some("production")
        );
        assert_eq!(
            web.extra.get("ports"),
            Some(&serde_json::json!(["3517:3517"]))
        );
        assert!(project.services["api"].extra.contains_key("build"));
    }

    #[tokio::test]
    async fn with_image_bindings_starts_from_empty_files() {
        let runtime = ComposeRuntime::new(
            ".",
            Vec::new(),
            Vec::new(),
            "rbx-image",
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .with_image_bindings(vec![ImageBindingService {
            name: "api".to_owned(),
            registry: "ghcr.io".to_owned(),
            repository: "platform/api".to_owned(),
            digest: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_owned(),
            environment: BTreeMap::from([("NODE_ENV".to_owned(), "production".to_owned())]),
            published_port: Some(8000),
        }]);
        let yaml = runtime
            .transformed_yaml(&BTreeMap::new(), UnresolvedInterpolation::Reject, false)
            .await
            .expect("image-only project");
        assert!(
            yaml.contains(
                "ghcr.io/platform/api@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            ),
            "start path must inject image@digest: {yaml}"
        );
        assert!(
            !yaml.contains("build:"),
            "image binding must not emit a build key: {yaml}"
        );
    }

    #[test]
    fn transformation_removes_remote_db_and_injects_process_environment() {
        let mut project = ComposeProject::default();
        project
            .services
            .insert("db".to_owned(), ComposeService::default());
        project.services.insert(
            "app".to_owned(),
            ComposeService {
                depends_on: serde_json::json!({"db": {"condition": "service_healthy"}}),
                ..ComposeService::default()
            },
        );
        let remote = ["db".to_owned()].into_iter().collect();
        let mappings = [(
            "app".to_owned(),
            [("DATABASE_URL".to_owned(), "DATABASE_URL".to_owned())]
                .into_iter()
                .collect(),
        )]
        .into_iter()
        .collect();
        let secrets = [(
            "DATABASE_URL".to_owned(),
            "postgresql://user:secret@example.test/app".to_owned(),
        )]
        .into_iter()
        .collect();
        let transformed = transform_project(project, &remote, &mappings, &secrets).unwrap();
        assert!(!transformed.services.contains_key("db"));
        let app = &transformed.services["app"];
        assert!(app.dependencies().is_empty());
        assert_eq!(
            app.environment.as_map()["DATABASE_URL"],
            "postgresql://user:secret@example.test/app"
        );
        assert!(matches!(app.environment, ComposeEnvironment::Map(_)));
    }

    #[test]
    fn transformed_dependency_free_service_omits_null_depends_on_but_keeps_non_null_forms() {
        let mut project = ComposeProject::default();
        project
            .services
            .insert("dependency-free".to_owned(), ComposeService::default());
        project.services.insert(
            "array-dependencies".to_owned(),
            ComposeService {
                depends_on: serde_json::json!(["database"]),
                ..ComposeService::default()
            },
        );
        project.services.insert(
            "object-dependencies".to_owned(),
            ComposeService {
                depends_on: serde_json::json!({"database": {"condition": "service_healthy"}}),
                ..ComposeService::default()
            },
        );

        let transformed = transform_project(
            project,
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        let serialized = serde_json::to_value(transformed).unwrap();
        let services = serialized["services"].as_object().unwrap();

        assert!(services["dependency-free"].get("depends_on").is_none());
        assert_eq!(
            services["array-dependencies"]["depends_on"],
            serde_json::json!(["database"])
        );
        assert_eq!(
            services["object-dependencies"]["depends_on"],
            serde_json::json!({"database": {"condition": "service_healthy"}})
        );
    }

    #[test]
    fn transformed_empty_environment_is_omitted_but_map_and_list_forms_remain() {
        let mut project = ComposeProject::default();
        project
            .services
            .insert("empty-environment".to_owned(), ComposeService::default());
        project.services.insert(
            "map-environment".to_owned(),
            ComposeService {
                environment: ComposeEnvironment::Map(
                    [("FOO".to_owned(), Some("bar".to_owned()))]
                        .into_iter()
                        .collect(),
                ),
                ..ComposeService::default()
            },
        );
        project.services.insert(
            "list-environment".to_owned(),
            ComposeService {
                environment: ComposeEnvironment::List(vec!["FOO=bar".to_owned()]),
                ..ComposeService::default()
            },
        );
        project.services.insert(
            "empty-map-environment".to_owned(),
            ComposeService {
                environment: ComposeEnvironment::Map(BTreeMap::new()),
                ..ComposeService::default()
            },
        );
        project.services.insert(
            "empty-list-environment".to_owned(),
            ComposeService {
                environment: ComposeEnvironment::List(Vec::new()),
                ..ComposeService::default()
            },
        );

        let transformed = transform_project(
            project,
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        let serialized = serde_json::to_value(transformed).unwrap();
        let services = serialized["services"].as_object().unwrap();

        assert!(services["empty-environment"].get("environment").is_none());
        assert_eq!(
            services["map-environment"]["environment"],
            serde_json::json!({"FOO": "bar"})
        );
        assert_eq!(
            services["list-environment"]["environment"],
            serde_json::json!(["FOO=bar"])
        );
        assert_eq!(
            services["empty-map-environment"]["environment"],
            serde_json::json!({})
        );
        assert_eq!(
            services["empty-list-environment"]["environment"],
            serde_json::json!([])
        );
    }

    fn project_with_reference(field: &str, reference: serde_json::Value) -> ComposeProject {
        let mut project = ComposeProject::default();
        project
            .services
            .insert("db".to_owned(), ComposeService::default());
        let mut app = ComposeService::default();
        app.extra.insert(field.to_owned(), reference);
        project.services.insert("app".to_owned(), app);
        project
    }

    fn assert_removed_service_reference_error(error: RepoboxError) {
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_pinned_service_reference_unsupported");
        assert!(error.suggestion.is_some());
    }

    #[test]
    fn links_to_a_removed_service_are_rejected() {
        let project = project_with_reference("links", serde_json::json!(["db:database"]));
        let remote = ["db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("links to a removed service must be rejected");

        assert_removed_service_reference_error(error);
    }

    #[test]
    fn network_mode_service_reference_to_a_removed_service_is_rejected() {
        let project = project_with_reference("network_mode", serde_json::json!("service:db"));
        let remote = ["db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("network_mode to a removed service must be rejected");

        assert_removed_service_reference_error(error);
    }

    #[test]
    fn volumes_from_a_removed_service_is_rejected() {
        let project = project_with_reference("volumes_from", serde_json::json!(["db:ro"]));
        let remote = ["db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("volumes_from a removed service must be rejected");

        assert_removed_service_reference_error(error);
    }

    #[test]
    fn references_to_surviving_services_are_preserved() {
        let links = serde_json::json!(["worker:jobs"]);
        let network_mode = serde_json::json!("service:worker");
        let volumes_from = serde_json::json!(["worker:ro", "container:db"]);
        let mut project = project_with_reference("links", links.clone());
        let app = project.services.get_mut("app").unwrap();
        app.extra
            .insert("network_mode".to_owned(), network_mode.clone());
        app.extra
            .insert("volumes_from".to_owned(), volumes_from.clone());
        project
            .services
            .insert("worker".to_owned(), ComposeService::default());
        let remote = ["db".to_owned()].into_iter().collect();

        let transformed =
            transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new()).unwrap();
        let extra = &transformed.services["app"].extra;

        assert_eq!(extra["links"], links);
        assert_eq!(extra["network_mode"], network_mode);
        assert_eq!(extra["volumes_from"], volumes_from);
    }

    #[test]
    fn removed_service_reference_error_names_every_offender_deterministically() {
        let mut project = project_with_reference("links", serde_json::json!(["db:database"]));
        project
            .services
            .insert("cache".to_owned(), ComposeService::default());
        let app = project.services.get_mut("app").unwrap();
        app.extra.insert(
            "network_mode".to_owned(),
            serde_json::json!("service:cache"),
        );
        let mut worker = ComposeService::default();
        worker
            .extra
            .insert("volumes_from".to_owned(), serde_json::json!(["db:ro"]));
        project.services.insert("worker".to_owned(), worker);
        let remote = ["cache".to_owned(), "db".to_owned()].into_iter().collect();

        let error = transform_project(project, &remote, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("every reference to a removed service must be rejected");

        assert_eq!(
            error.message,
            "Compose services reference removed services: app.links=\"db:database\", app.network_mode=\"service:cache\", worker.volumes_from=\"db:ro\""
        );
    }

    #[test]
    fn status_parser_accepts_array_and_json_lines() {
        let array = r#"[{"Service":"web","State":"running"}]"#;
        let lines = "{\"Service\":\"web\",\"State\":\"running\"}\n{\"Service\":\"worker\",\"State\":\"exited\"}\n";
        assert_eq!(parse_status_values(array).unwrap().len(), 1);
        assert_eq!(parse_status_values(lines).unwrap().len(), 2);
    }

    #[test]
    fn transformed_yaml_cannot_be_interpolated_a_second_time() {
        let yaml =
            "required: ${MISSING:?required}\nliteral: $$HOME\nshorthand: $MISSING\n".to_owned();
        assert_eq!(
            finalize_transformed_yaml(yaml.clone(), UnresolvedInterpolation::PreserveForLifecycle),
            "required: $${MISSING:?required}\nliteral: $$HOME\nshorthand: $$MISSING\n"
        );
        assert_eq!(
            finalize_transformed_yaml(yaml.clone(), UnresolvedInterpolation::Reject),
            yaml
        );
    }
}
