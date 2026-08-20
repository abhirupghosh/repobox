use std::collections::BTreeMap;

use repobox_core::runtime::RuntimeStatus;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use repobox_process::{
    InterruptDelivery, OperationCancellation, RuntimeCleanupDriver, RuntimeCleanupIdentity,
    RuntimeCleanupReport, RuntimeLogOptions, RuntimeLogStream,
};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RuntimeGroupKind {
    Compose,
    #[allow(dead_code)]
    Native,
}

/// One reachable local workload selected by the private stack resolver.
pub(crate) struct SupervisedInstance {
    pub(crate) name: String,
    pub(crate) member: String,
    pub(crate) driver: Box<dyn RuntimeCleanupDriver>,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) cleanup_identity: RuntimeCleanupIdentity,
    pub(crate) kind: RuntimeGroupKind,
}

/// A log line tagged with the stable workspace identity of its source.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct SupervisedLogLine {
    pub(crate) instance: String,
    pub(crate) member: String,
    pub(crate) service: String,
    pub(crate) stream: String,
    pub(crate) line: String,
}

/// A typed cleanup result retained until every exact-owned resource is absent.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(crate) struct SupervisedCleanupReport {
    pub(crate) instances: BTreeMap<String, RuntimeCleanupReport>,
}

#[derive(Debug)]
pub(crate) struct SupervisedCleanupAttempt {
    pub(crate) report: SupervisedCleanupReport,
    pub(crate) failures: Vec<String>,
}

impl SupervisedCleanupAttempt {
    /// The error to surface for `cause`, given how this rollback went.
    ///
    /// A rollback that could not finish outranks the failure that triggered it.
    /// The leftovers are what the next `repobox stack up` refuses on, so an
    /// operator shown only the original cause is told the least actionable half
    /// of what happened. The cause is still carried, because it is the reason
    /// the rollback ran at all.
    pub(crate) fn surfaced_error(&self, cause: RepoboxError) -> RepoboxError {
        if self.failures.is_empty() && self.report.is_complete() {
            return cause;
        }
        let residue = if self.failures.is_empty() {
            "rollback left exact-owned resources behind".to_owned()
        } else {
            format!("rollback failed: {}", self.failures.join(", "))
        };
        cleanup_incomplete(format!("{} ({residue})", cause.message))
    }
}

#[derive(Debug)]
pub(crate) struct SupervisedStartFailure {
    pub(crate) error: RepoboxError,
    pub(crate) rollback: SupervisedCleanupAttempt,
}

#[derive(Debug)]
pub(crate) struct MergedLogStream {
    receiver: mpsc::Receiver<Result<SupervisedLogLine>>,
    cancellation: OperationCancellation,
    tasks: Vec<JoinHandle<()>>,
}

impl MergedLogStream {
    pub(crate) async fn recv(&mut self) -> Option<Result<SupervisedLogLine>> {
        self.receiver.recv().await
    }

    pub(crate) fn cancel(&self) {
        self.cancellation.cancel();
    }

    #[cfg(test)]
    pub(crate) async fn shutdown(mut self) {
        self.cancellation.cancel();
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
    }
}

impl Drop for MergedLogStream {
    fn drop(&mut self) {
        self.cancellation.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl SupervisedCleanupReport {
    pub(crate) fn is_complete(&self) -> bool {
        self.instances
            .values()
            .all(|report| report.remaining.is_empty())
    }
}

/// Starts, observes, and cleans an ordered set of local runtimes.
pub(crate) struct RuntimeSupervisor {
    instances: Vec<SupervisedInstance>,
}

impl RuntimeSupervisor {
    pub(crate) fn new(instances: Vec<SupervisedInstance>) -> Self {
        debug_assert!(
            instances
                .iter()
                .skip_while(|instance| instance.kind == RuntimeGroupKind::Compose)
                .all(|instance| instance.kind == RuntimeGroupKind::Native),
            "Compose groups must precede Native workloads"
        );
        Self { instances }
    }

    pub(crate) fn instances(&self) -> &[SupervisedInstance] {
        &self.instances
    }

    /// Start each workload exactly once in resolver order.
    pub(crate) async fn start_all(
        &self,
        detach: bool,
        cancellation: &OperationCancellation,
    ) -> std::result::Result<(), SupervisedStartFailure> {
        for (started, instance) in self.instances.iter().enumerate() {
            if let Err(error) = instance.driver.start(&instance.environment, detach).await {
                // Include the failed instance: start may have mutated resources before Err.
                let rollback = self
                    .cleanup_prefix_detailed(started + 1, cancellation)
                    .await;
                let cause = RepoboxError::new(
                    error.kind,
                    error.code,
                    format!(
                        "runtime instance `{}` failed to start: {}",
                        instance.name, error.message
                    ),
                )
                .with_suggestion(error.suggestion.unwrap_or_else(|| {
                    "Inspect the failed runtime and retry `repobox stack up`.".to_owned()
                }));
                let error = rollback.surfaced_error(cause);
                return Err(SupervisedStartFailure { error, rollback });
            }
        }
        Ok(())
    }

    /// Destructively clean every instance in exact reverse resolver order.
    #[allow(dead_code)]
    pub(crate) async fn cleanup_all(
        &self,
        cancellation: &OperationCancellation,
    ) -> Result<SupervisedCleanupReport> {
        let attempt = self.cleanup_all_detailed(cancellation).await;
        if attempt.failures.is_empty() {
            Ok(attempt.report)
        } else {
            Err(stop_failed(&attempt.failures))
        }
    }

    pub(crate) async fn cleanup_all_detailed(
        &self,
        cancellation: &OperationCancellation,
    ) -> SupervisedCleanupAttempt {
        self.cleanup_prefix_detailed(self.instances.len(), cancellation)
            .await
    }

    async fn cleanup_prefix_detailed(
        &self,
        count: usize,
        cancellation: &OperationCancellation,
    ) -> SupervisedCleanupAttempt {
        let mut reports = BTreeMap::new();
        let mut failures = Vec::new();
        for instance in self.instances[..count].iter().rev() {
            match instance
                .driver
                .cleanup(&instance.cleanup_identity, cancellation)
                .await
            {
                Ok(report) => {
                    reports.insert(instance.name.clone(), report);
                }
                Err(failure) => {
                    reports.insert(instance.name.clone(), failure.report);
                    failures.push(format!("{} ({})", instance.name, failure.error.code));
                }
            }
        }
        SupervisedCleanupAttempt {
            report: SupervisedCleanupReport { instances: reports },
            failures,
        }
    }

    pub(crate) async fn restart(&self, instance: &str, service: Option<&str>) -> Result<()> {
        let selected = self
            .instances
            .iter()
            .find(|candidate| candidate.name == instance)
            .ok_or_else(|| {
                RepoboxError::new(
                    StackErrorCode::RuntimeInstanceNotFound.kind(),
                    StackErrorCode::RuntimeInstanceNotFound.code(),
                    format!("runtime instance `{instance}` was not found"),
                )
                .with_suggestion(StackErrorCode::RuntimeInstanceNotFound.suggestion())
            })?;
        selected.driver.restart(service).await
    }

    pub(crate) async fn status_all(&self) -> Result<Vec<(String, RuntimeStatus)>> {
        let mut statuses = Vec::with_capacity(self.instances.len());
        for instance in &self.instances {
            statuses.push((instance.name.clone(), instance.driver.status().await?));
        }
        Ok(statuses)
    }

    /// Request exactly one stream from each driver and merge tagged lines.
    pub(crate) async fn merged_logs(&self, options: &RuntimeLogOptions) -> Result<MergedLogStream> {
        let capacity = self.instances.len().max(1) * 32;
        let (sender, receiver) = mpsc::channel(capacity);
        let cancellation = OperationCancellation::default();
        let mut prepared = Vec::with_capacity(self.instances.len());
        for instance in &self.instances {
            prepared.push((
                instance.name.clone(),
                instance.member.clone(),
                instance.driver.take_log_stream(options).await?,
            ));
        }
        let mut tasks = Vec::with_capacity(prepared.len());
        for (instance_name, member, stream) in prepared {
            let sender = sender.clone();
            let task_cancellation = cancellation.clone();
            tasks.push(tokio::spawn(run_log_stream(
                instance_name,
                member,
                stream,
                sender,
                task_cancellation,
            )));
        }
        drop(sender);
        Ok(MergedLogStream {
            receiver,
            cancellation,
            tasks,
        })
    }
}

async fn run_log_stream(
    instance: String,
    member: String,
    mut stream: RuntimeLogStream,
    sender: mpsc::Sender<Result<SupervisedLogLine>>,
    cancellation: OperationCancellation,
) {
    let Some(stdout) = stream.take_stdout() else {
        let _ = sender
            .send(Err(invalid_log_stream(&instance, "stdout")))
            .await;
        return;
    };
    let Some(stderr) = stream.take_stderr() else {
        let _ = sender
            .send(Err(invalid_log_stream(&instance, "stderr")))
            .await;
        return;
    };
    let (line_sender, mut lines) = mpsc::channel::<(&'static str, String)>(64);
    let stdout_task = tokio::spawn(read_log_lines(stdout, "stdout", line_sender.clone()));
    let stderr_task = tokio::spawn(read_log_lines(stderr, "stderr", line_sender));
    let fallback_service = stream.diagnostic_service.to_owned();
    let compose_format = stream.compose_format;
    let mut interrupted = false;
    loop {
        tokio::select! {
            () = cancellation.cancelled() => {
                interrupted = true;
                break;
            }
            item = lines.recv() => {
                let Some((source, line)) = item else { break; };
                let (service, line) = if compose_format && source == "stdout" {
                    parse_compose_line(&line, &fallback_service)
                } else {
                    (fallback_service.clone(), line)
                };
                if sender.send(Ok(SupervisedLogLine {
                    instance: instance.clone(),
                    member: member.clone(),
                    service,
                    stream: source.to_owned(),
                    line,
                })).await.is_err() {
                    interrupted = true;
                    break;
                }
            }
        }
    }
    stdout_task.abort();
    stderr_task.abort();
    let result = if interrupted {
        stream
            .stop_interrupted(InterruptDelivery::FORWARD)
            .await
            .map(|_| ())
    } else {
        stream.wait().await.map(|_| ()).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                stream.failure_code,
                format!("{} wait failed: {error}", stream.process_label),
            )
            .with_suggestion("Retry the bounded log request for the exact runtime instance.")
        })
    };
    if let Err(error) = result {
        let _ = sender.send(Err(error)).await;
    }
}

async fn read_log_lines<R>(
    reader: R,
    source: &'static str,
    sender: mpsc::Sender<(&'static str, String)>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if sender.send((source, line)).await.is_err() {
            break;
        }
    }
}

fn invalid_log_stream(instance: &str, missing: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "runtime_log_stream_invalid",
        format!("runtime instance `{instance}` did not provide {missing}"),
    )
    .with_suggestion("Retry the bounded log request for the exact runtime instance.")
}

fn parse_compose_line(line: &str, fallback: &str) -> (String, String) {
    line.split_once(" | ").map_or_else(
        || (fallback.to_owned(), line.to_owned()),
        |(service, payload)| (service.trim().to_owned(), payload.to_owned()),
    )
}

fn cleanup_incomplete(message: impl Into<String>) -> RepoboxError {
    StackErrorCode::RuntimeSupervisorCleanupIncomplete.error(message)
}

#[allow(dead_code)]
fn stop_failed(failures: &[String]) -> RepoboxError {
    StackErrorCode::RuntimeSupervisorStopFailed.error(format!(
        "runtime cleanup failed for instance(s): {}",
        failures.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use repobox_core::runtime::{RuntimeDetection, RuntimeDriver};
    use repobox_process::{
        RuntimeCleanupFailure, RuntimeLogStream, RuntimeOwnedResource, RuntimeResourceDisposition,
        RuntimeResourceKind, cleanup_identity_ambiguous,
    };

    use super::*;

    #[derive(Clone)]
    struct FakeDriver {
        name: String,
        calls: Arc<Mutex<Vec<String>>>,
        fail_start: bool,
        fail_cleanup: bool,
        cleanup_remaining: Vec<RuntimeOwnedResource>,
        cleanup_identities: Arc<Mutex<Vec<RuntimeCleanupIdentity>>>,
        log_requests: Arc<Mutex<usize>>,
    }

    impl FakeDriver {
        fn new(name: &str, calls: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                name: name.to_owned(),
                calls,
                fail_start: false,
                fail_cleanup: false,
                cleanup_remaining: Vec::new(),
                cleanup_identities: Arc::new(Mutex::new(Vec::new())),
                log_requests: Arc::new(Mutex::new(0)),
            }
        }
    }

    #[async_trait]
    impl RuntimeDriver for FakeDriver {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn instance(&self) -> &str {
            &self.name
        }

        async fn detect(&self, _repository: &Path) -> Result<RuntimeDetection> {
            Ok(RuntimeDetection::default())
        }

        async fn status(&self) -> Result<RuntimeStatus> {
            Ok(RuntimeStatus {
                running: true,
                services: Vec::new(),
            })
        }

        async fn start(
            &self,
            _environment: &BTreeMap<String, String>,
            _detach: bool,
        ) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("start:{}", self.name));
            if self.fail_start {
                Err(RepoboxError::new(
                    ErrorKind::Runtime,
                    "fake_start_failed",
                    "fake start failed",
                ))
            } else {
                Ok(())
            }
        }

        async fn stop(&self) -> Result<()> {
            Ok(())
        }

        async fn restart(&self, _service: Option<&str>) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("restart:{}", self.name));
            Ok(())
        }
    }

    #[async_trait]
    impl repobox_process::RuntimeLogDriver for FakeDriver {
        async fn take_log_stream(&self, _options: &RuntimeLogOptions) -> Result<RuntimeLogStream> {
            let duplicate = {
                let mut requests = self.log_requests.lock().unwrap();
                *requests += 1;
                *requests > 1
            };
            if duplicate {
                return Err(RepoboxError::new(
                    ErrorKind::Conflict,
                    "fake_duplicate_log_request",
                    "fake duplicate log request",
                ));
            }
            let mut command = tokio::process::Command::new("sh");
            command
                .args(["-c", "printf 'service | line\\n'"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            RuntimeLogStream::new(
                command.spawn().unwrap(),
                repobox_process::RuntimeChildControl::Immediate,
                true,
                "fake",
                "fake_logs_failed",
                "fake logs",
            )
            .await
        }
    }

    #[async_trait]
    impl RuntimeCleanupDriver for FakeDriver {
        async fn cleanup(
            &self,
            identity: &RuntimeCleanupIdentity,
            _cancellation: &OperationCancellation,
        ) -> std::result::Result<RuntimeCleanupReport, RuntimeCleanupFailure> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("cleanup:{}", self.name));
            self.cleanup_identities
                .lock()
                .unwrap()
                .push(identity.clone());
            let report = RuntimeCleanupReport {
                remaining: self.cleanup_remaining.clone(),
                ..RuntimeCleanupReport::default()
            };
            if self.fail_cleanup {
                Err(RuntimeCleanupFailure {
                    error: cleanup_identity_ambiguous("fake cleanup failed"),
                    report,
                })
            } else {
                Ok(report)
            }
        }
    }

    fn identity(name: &str) -> RuntimeCleanupIdentity {
        RuntimeCleanupIdentity::new(
            "d8c19a54-e275-4d91-9e6d-bf22d1a3a31c",
            name,
            "native",
            name,
            None,
        )
        .unwrap()
    }

    fn instance(driver: FakeDriver) -> SupervisedInstance {
        instance_with_kind(driver, RuntimeGroupKind::Native)
    }

    fn instance_with_kind(driver: FakeDriver, kind: RuntimeGroupKind) -> SupervisedInstance {
        let name = driver.name.clone();
        SupervisedInstance {
            name: name.clone(),
            member: name.clone(),
            driver: Box::new(driver),
            environment: BTreeMap::new(),
            cleanup_identity: identity(&name),
            kind,
        }
    }

    async fn assert_starts_each_workload_once() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new(vec![
            instance(FakeDriver::new("api", calls.clone())),
            instance(FakeDriver::new("worker", calls.clone())),
        ]);
        supervisor
            .start_all(false, &OperationCancellation::default())
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), ["start:api", "start:worker"]);
    }

    #[tokio::test]
    async fn supervisor_starts_each_workload_once() {
        assert_starts_each_workload_once().await;
    }

    #[tokio::test]
    async fn supervisor_cleanup_uses_durable_identity_in_reverse_order() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let first = FakeDriver::new("api", calls.clone());
        let first_identities = first.cleanup_identities.clone();
        let second = FakeDriver::new("worker", calls.clone());
        let second_identities = second.cleanup_identities.clone();
        let supervisor = RuntimeSupervisor::new(vec![instance(first), instance(second)]);
        supervisor
            .cleanup_all(&OperationCancellation::default())
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), ["cleanup:worker", "cleanup:api"]);
        assert_eq!(
            first_identities.lock().unwrap().as_slice(),
            &[identity("api")]
        );
        assert_eq!(
            second_identities.lock().unwrap().as_slice(),
            &[identity("worker")]
        );
    }

    #[tokio::test]
    async fn supervisor_mid_start_failure_rolls_back_in_reverse_order() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let first = FakeDriver::new("api", calls.clone());
        let mut second = FakeDriver::new("worker", calls.clone());
        second.fail_start = true;
        let supervisor = RuntimeSupervisor::new(vec![instance(first), instance(second)]);
        let failure = supervisor
            .start_all(false, &OperationCancellation::default())
            .await
            .unwrap_err();
        assert_eq!(failure.error.code, "fake_start_failed");
        assert!(failure.rollback.report.is_complete());
        assert_eq!(
            *calls.lock().unwrap(),
            ["start:api", "start:worker", "cleanup:worker", "cleanup:api"]
        );
    }

    fn remaining_network(name: &str) -> RuntimeOwnedResource {
        RuntimeOwnedResource {
            kind: RuntimeResourceKind::Network,
            engine_name: name.to_owned(),
            immutable_id: Some(format!("{name}-id")),
            disposition: RuntimeResourceDisposition::Owned,
            reason: Some("exact-owned network remains".to_owned()),
        }
    }

    #[tokio::test]
    async fn supervisor_first_group_start_failure_cleans_that_group_and_retains_remaining() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut compose = FakeDriver::new("compose", calls.clone());
        compose.fail_start = true;
        compose.cleanup_remaining = vec![remaining_network("compose-net")];
        let supervisor = RuntimeSupervisor::new(vec![
            instance_with_kind(compose, RuntimeGroupKind::Compose),
            instance_with_kind(
                FakeDriver::new("api", calls.clone()),
                RuntimeGroupKind::Native,
            ),
        ]);
        let failure = supervisor
            .start_all(false, &OperationCancellation::default())
            .await
            .unwrap_err();
        assert_eq!(failure.error.code, "runtime_supervisor_cleanup_incomplete");
        assert!(failure.rollback.failures.is_empty());
        assert!(!failure.rollback.report.is_complete());
        assert_eq!(
            failure.rollback.report.instances["compose"].remaining,
            [remaining_network("compose-net")]
        );
        assert!(!failure.rollback.report.instances.contains_key("api"));
        assert_eq!(*calls.lock().unwrap(), ["start:compose", "cleanup:compose"]);
    }

    #[tokio::test]
    async fn supervisor_rollback_failure_is_cleanup_incomplete() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut first = FakeDriver::new("api", calls.clone());
        first.fail_cleanup = true;
        let mut second = FakeDriver::new("worker", calls);
        second.fail_start = true;
        let supervisor = RuntimeSupervisor::new(vec![instance(first), instance(second)]);
        let failure = supervisor
            .start_all(false, &OperationCancellation::default())
            .await
            .unwrap_err();
        assert_eq!(failure.error.code, "runtime_supervisor_cleanup_incomplete");
        assert_eq!(failure.rollback.failures.len(), 1);
    }

    fn attempt(
        remaining: Vec<RuntimeOwnedResource>,
        failures: Vec<String>,
    ) -> SupervisedCleanupAttempt {
        let mut report = SupervisedCleanupReport::default();
        report.instances.insert(
            "compose".to_owned(),
            RuntimeCleanupReport {
                remaining,
                ..RuntimeCleanupReport::default()
            },
        );
        SupervisedCleanupAttempt { report, failures }
    }

    /// The leftovers are what the next `stack up` refuses on, so they must reach
    /// the operator -- but so must the failure that caused the rollback, or the
    /// report says what is wrong without saying why.
    #[test]
    fn an_incomplete_rollback_outranks_its_cause_without_discarding_it() {
        let cause = StackErrorCode::LocalStateNotReady
            .error("local state `postgres` did not answer on 127.0.0.1:16432 within 60 seconds");

        let surfaced = attempt(vec![remaining_network("compose-net")], Vec::new())
            .surfaced_error(cause.clone());
        assert_eq!(surfaced.code, "runtime_supervisor_cleanup_incomplete");
        assert!(
            surfaced.message.contains("`postgres`"),
            "{}",
            surfaced.message
        );
        assert!(
            surfaced
                .message
                .contains("rollback left exact-owned resources behind"),
            "{}",
            surfaced.message
        );

        let surfaced = attempt(Vec::new(), vec!["compose (compose_stop_failed)".to_owned()])
            .surfaced_error(cause);
        assert_eq!(surfaced.code, "runtime_supervisor_cleanup_incomplete");
        assert!(
            surfaced.message.contains("`postgres`"),
            "{}",
            surfaced.message
        );
        assert!(
            surfaced.message.contains("compose_stop_failed"),
            "{}",
            surfaced.message
        );
    }

    /// A rollback that finished has nothing to add, so the cause must pass
    /// through untouched -- code, message, and suggestion.
    #[test]
    fn a_complete_rollback_surfaces_its_cause_unchanged() {
        let cause = StackErrorCode::LocalStateNotReady.error("local state `redis` did not answer");
        let surfaced = attempt(Vec::new(), Vec::new()).surfaced_error(cause.clone());

        assert_eq!(surfaced.code, cause.code);
        assert_eq!(surfaced.message, cause.message);
        assert_eq!(surfaced.suggestion, cause.suggestion);
    }

    #[tokio::test]
    async fn supervisor_unknown_restart_instance_is_not_found() {
        let supervisor = RuntimeSupervisor::new(Vec::new());
        let error = supervisor.restart("missing", None).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound);
        assert_eq!(error.code, "runtime_instance_not_found");
    }

    #[tokio::test]
    async fn supervisor_groups_compose_once_then_native_workloads() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new(vec![
            instance_with_kind(
                FakeDriver::new("compose", calls.clone()),
                RuntimeGroupKind::Compose,
            ),
            instance_with_kind(
                FakeDriver::new("api", calls.clone()),
                RuntimeGroupKind::Native,
            ),
            instance_with_kind(
                FakeDriver::new("worker", calls.clone()),
                RuntimeGroupKind::Native,
            ),
        ]);
        assert_eq!(supervisor.instances()[0].kind, RuntimeGroupKind::Compose);
        assert!(
            supervisor.instances()[1..]
                .iter()
                .all(|instance| instance.kind == RuntimeGroupKind::Native)
        );
        supervisor
            .start_all(false, &OperationCancellation::default())
            .await
            .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            ["start:compose", "start:api", "start:worker"]
        );
    }

    async fn assert_one_compose_log_stream_without_second_start() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new("api", calls.clone());
        let log_requests = driver.log_requests.clone();
        let supervisor =
            RuntimeSupervisor::new(vec![instance_with_kind(driver, RuntimeGroupKind::Compose)]);
        supervisor
            .start_all(false, &OperationCancellation::default())
            .await
            .unwrap();
        let mut logs = supervisor
            .merged_logs(&RuntimeLogOptions {
                service: None,
                follow: false,
                tail: 10,
            })
            .await
            .unwrap();
        assert_eq!(logs.recv().await.unwrap().unwrap().line, "line");
        assert_eq!(*calls.lock().unwrap(), ["start:api"]);
        assert_eq!(*log_requests.lock().unwrap(), 1);
        logs.shutdown().await;
    }

    #[tokio::test]
    async fn supervisor_native_logs_reconnect_from_fresh_cli() {
        // P3-5A owns the executable-level fresh-process proof. The supervisor contract records
        // Native as a durable endpoint group and never asks its in-memory driver for a child.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new("api", calls);
        let requests = driver.log_requests.clone();
        let supervisor =
            RuntimeSupervisor::new(vec![instance_with_kind(driver, RuntimeGroupKind::Native)]);
        assert_eq!(supervisor.instances()[0].kind, RuntimeGroupKind::Native);
        assert_eq!(*requests.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn supervisor_compose_logs_spawn_one_follower() {
        assert_one_compose_log_stream_without_second_start().await;
    }

    #[tokio::test]
    async fn supervisor_duplicate_log_request_is_refused() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new(vec![instance(FakeDriver::new("api", calls))]);
        let options = RuntimeLogOptions {
            service: None,
            follow: false,
            tail: 10,
        };
        let _first = supervisor.merged_logs(&options).await.unwrap();
        let error = supervisor.merged_logs(&options).await.unwrap_err();
        assert_eq!(error.code, "fake_duplicate_log_request");
    }
}
