//! Reusable child-process supervision and cooperative cancellation for Repobox runtimes.

use std::collections::VecDeque;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::time::Duration;

use async_trait::async_trait;
use repobox_core::runtime::RuntimeDriver;
use repobox_core::{ErrorKind, RepoboxError, Result};
use serde::{Deserialize, Serialize};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::watch;

const NATIVE_RUNTIME_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);
const FOREGROUND_SIGNAL_PROPAGATION_GRACE_PERIOD: Duration = Duration::from_millis(50);

/// Selects one runtime log stream without exposing a concrete runtime adapter.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RuntimeLogOptions {
    pub service: Option<String>,
    pub follow: bool,
    pub tail: usize,
}

/// A live runtime log process plus the metadata required by Repobox's stream renderer.
pub struct RuntimeLogStream {
    child: ManagedRuntimeChild,
    pub compose_format: bool,
    pub diagnostic_service: &'static str,
    pub failure_code: &'static str,
    pub process_label: &'static str,
    release_on_drop: RuntimeLogRelease,
}

#[derive(Default)]
struct RuntimeLogRelease(Option<Box<dyn FnOnce() + Send + Sync>>);

impl Drop for RuntimeLogRelease {
    fn drop(&mut self) {
        self.release();
    }
}

impl RuntimeLogRelease {
    fn release(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

impl RuntimeLogStream {
    /// Wraps a newly spawned log process under the requested child-control policy.
    pub async fn new(
        child: Child,
        control: RuntimeChildControl,
        compose_format: bool,
        diagnostic_service: &'static str,
        failure_code: &'static str,
        process_label: &'static str,
    ) -> Result<Self> {
        Ok(Self::from_managed(
            ManagedRuntimeChild::new(child, control).await?,
            compose_format,
            diagnostic_service,
            failure_code,
            process_label,
        ))
    }

    /// Transfers an existing validated child into a log stream without re-wrapping it.
    pub fn from_managed(
        child: ManagedRuntimeChild,
        compose_format: bool,
        diagnostic_service: &'static str,
        failure_code: &'static str,
        process_label: &'static str,
    ) -> Self {
        Self {
            child,
            compose_format,
            diagnostic_service,
            failure_code,
            process_label,
            release_on_drop: RuntimeLogRelease::default(),
        }
    }

    /// Runs a driver-owned release callback when the stream is reaped or dropped.
    pub fn with_release_on_drop(mut self, release: impl FnOnce() + Send + Sync + 'static) -> Self {
        self.release_on_drop.0 = Some(Box::new(release));
        self
    }

    /// Takes the stream's piped standard output, if it has not already been taken.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.take_stdout()
    }

    /// Takes the stream's piped standard error, if it has not already been taken.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.take_stderr()
    }

    /// Waits for the stream child to exit without separating it from its release guard.
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        self.release_on_drop.release();
        Ok(status)
    }

    /// Stops an interrupted stream under its validated child-control policy.
    pub async fn stop_interrupted(
        &mut self,
        delivery: InterruptDelivery,
    ) -> Result<(std::process::ExitStatus, bool)> {
        let result = stop_interrupted_runtime(&mut self.child, delivery).await?;
        self.release_on_drop.release();
        Ok(result)
    }

    /// Returns the validated policy controlling interruption and cleanup.
    pub fn control(&self) -> RuntimeChildControl {
        self.child.control()
    }
}

/// Object-safe process extension for runtime adapters that can provide live logs.
#[async_trait]
pub trait RuntimeLogDriver: RuntimeDriver {
    async fn take_log_stream(&self, options: &RuntimeLogOptions) -> Result<RuntimeLogStream>;
}

/// Version of the private, state-directory-scoped Native control protocol.
pub const NATIVE_CONTROL_PROTOCOL_VERSION: u8 = 1;
/// Maximum request or response frame accepted by the private Native endpoint.
pub const NATIVE_CONTROL_MAX_FRAME_BYTES: usize = 64 * 1024;
/// Maximum simultaneous clients served by one Native endpoint.
pub const NATIVE_CONTROL_MAX_CONNECTIONS: usize = 8;
/// Maximum records retained by one Native endpoint.
pub const NATIVE_LOG_MAX_RECORDS: usize = 2_048;
/// Maximum total redacted bytes retained by one Native endpoint.
pub const NATIVE_LOG_MAX_BYTES: usize = 1024 * 1024;
/// Maximum redacted bytes retained for one logical output line.
pub const NATIVE_LOG_MAX_LINE_BYTES: usize = 16 * 1024;
/// Deadline applied independently to endpoint reads, writes, and idle clients.
pub const NATIVE_CONTROL_DEADLINE: Duration = Duration::from_secs(5);

/// Exact, secret-free authority for reconnecting to one Native workload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeControlIdentity {
    pub invocation_id: uuid::Uuid,
    pub instance: String,
    pub endpoint_name: String,
    pub socket_device: u64,
    pub socket_inode: u64,
    pub pid: u32,
    pub process_start_identity: String,
}

/// One redacted record retained by the process-owned bounded log ring.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLogRecord {
    pub sequence: u64,
    pub stream: NativeLogStream,
    pub line: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeLogStream {
    Stdout,
    Stderr,
}

/// Secret-free retention facts safe to place in lifecycle state and diagnostics.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRetentionCounters {
    pub retained_records: usize,
    pub dropped_records: u64,
    pub truncated_records: u64,
}

/// Process-owned bounded ring. Redaction is always applied before insertion.
#[derive(Debug, Default)]
pub struct NativeLogRing {
    records: VecDeque<NativeLogRecord>,
    retained_bytes: usize,
    next_sequence: u64,
    dropped_records: u64,
    truncated_records: u64,
}

impl NativeLogRing {
    pub fn push_redacted(
        &mut self,
        stream: NativeLogStream,
        bytes: &[u8],
        redactor: &repobox_core::redaction::SecretRedactor,
        truncated: bool,
    ) {
        let mut line = if truncated || bytes.len() > NATIVE_LOG_MAX_LINE_BYTES {
            self.truncated_records = self.truncated_records.saturating_add(1);
            "[TRUNCATED]".to_owned()
        } else {
            redactor.redact(&String::from_utf8_lossy(bytes))
        };
        if line.len() > NATIVE_LOG_MAX_LINE_BYTES {
            let mut boundary = NATIVE_LOG_MAX_LINE_BYTES;
            while !line.is_char_boundary(boundary) {
                boundary -= 1;
            }
            line.truncate(boundary);
            self.truncated_records = self.truncated_records.saturating_add(1);
        }
        let record_bytes = line.len();
        while !self.records.is_empty()
            && (self.records.len() >= NATIVE_LOG_MAX_RECORDS
                || self.retained_bytes.saturating_add(record_bytes) > NATIVE_LOG_MAX_BYTES)
        {
            if let Some(removed) = self.records.pop_front() {
                self.retained_bytes = self.retained_bytes.saturating_sub(removed.line.len());
                self.dropped_records = self.dropped_records.saturating_add(1);
            }
        }
        if record_bytes > NATIVE_LOG_MAX_BYTES {
            self.dropped_records = self.dropped_records.saturating_add(1);
            return;
        }
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        self.retained_bytes = self.retained_bytes.saturating_add(record_bytes);
        self.records.push_back(NativeLogRecord {
            sequence,
            stream,
            line,
        });
    }

    pub fn tail(&self, count: usize) -> Vec<NativeLogRecord> {
        let count = count.min(NATIVE_LOG_MAX_RECORDS).min(self.records.len());
        self.records
            .iter()
            .skip(self.records.len().saturating_sub(count))
            .cloned()
            .collect()
    }

    pub fn after(&self, sequence: Option<u64>) -> Vec<NativeLogRecord> {
        self.records
            .iter()
            .filter(|record| sequence.is_none_or(|sequence| record.sequence > sequence))
            .cloned()
            .collect()
    }

    pub fn counters(&self) -> NativeRetentionCounters {
        NativeRetentionCounters {
            retained_records: self.records.len(),
            dropped_records: self.dropped_records,
            truncated_records: self.truncated_records,
        }
    }
}

/// Incremental newline assembler that stays bounded while always draining its
/// producer. Overlong lines retain only their bounded prefix until newline.
#[derive(Debug, Default)]
pub struct NativeLogAssembler {
    pending: Vec<u8>,
    discarding_overlong: bool,
}

impl NativeLogAssembler {
    pub fn ingest(
        &mut self,
        stream: NativeLogStream,
        bytes: &[u8],
        redactor: &repobox_core::redaction::SecretRedactor,
        ring: &mut NativeLogRing,
    ) {
        for &byte in bytes {
            if byte == b'\n' {
                ring.push_redacted(stream, &self.pending, redactor, self.discarding_overlong);
                self.pending.clear();
                self.discarding_overlong = false;
            } else if self.pending.len() < NATIVE_LOG_MAX_LINE_BYTES {
                self.pending.push(byte);
            } else {
                // Once a logical line is overlong, discard its retained raw
                // prefix as well. Emitting a fixed marker at newline/EOF keeps
                // memory bounded and cannot reveal a secret spanning the cap.
                self.pending.clear();
                self.discarding_overlong = true;
            }
        }
    }

    pub fn finish(
        &mut self,
        stream: NativeLogStream,
        redactor: &repobox_core::redaction::SecretRedactor,
        ring: &mut NativeLogRing,
    ) {
        if !self.pending.is_empty() || self.discarding_overlong {
            ring.push_redacted(stream, &self.pending, redactor, self.discarding_overlong);
            self.pending.clear();
            self.discarding_overlong = false;
        }
    }
}

/// Only operations admitted by the private Native endpoint.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "operation", deny_unknown_fields)]
pub enum NativeControlRequest {
    Status,
    Tail { count: usize },
    Follow,
    Restart,
    Down,
    Reconcile,
}

/// A bounded response from one exact Native endpoint.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "result", deny_unknown_fields)]
pub enum NativeControlResponse {
    Status {
        phase: String,
        pid: Option<u32>,
        process_start_identity: Option<String>,
        retention: NativeRetentionCounters,
    },
    Logs {
        records: Vec<NativeLogRecord>,
        retention: NativeRetentionCounters,
    },
    Acknowledged {
        phase: String,
        pid: Option<u32>,
        process_start_identity: Option<String>,
    },
}

/// Object-safe process-owned extension used by Native runtime adapters and the
/// durable private supervisor. Implementations must authenticate and verify
/// `identity` before mutation; callers never receive a live child handle.
#[async_trait]
pub trait NativeControlDriver: RuntimeLogDriver {
    async fn native_control(
        &self,
        identity: &NativeControlIdentity,
        request: &NativeControlRequest,
    ) -> Result<NativeControlResponse>;
}

/// Stable, non-secret refusal shared by every durable Native protocol failure.
pub fn native_control_state_invalid(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Conflict,
        "stack_state_invalid",
        message,
    )
    .with_suggestion(
        "Do not signal processes or delete state blindly; inspect repobox stack status --json and repair the reported state or process identity before retrying.",
    )
}

/// Docker resource kinds that may participate in durable cleanup authority.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeResourceKind {
    Container,
    Volume,
    Network,
}

/// One exact external resource excluded from ownership and deletion.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct RuntimeDeclaredExternal {
    pub kind: RuntimeResourceKind,
    pub engine_name: String,
}

/// Immutable, secret-free authority prepared from the exact transformed project before start.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeCleanupAuthority {
    pub schema_version: u8,
    pub declared_externals: Vec<RuntimeDeclaredExternal>,
    pub ownership_projection_sha256: String,
}

/// Durable identity for exactly one runtime invocation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeCleanupIdentity {
    pub invocation_id: uuid::Uuid,
    pub runtime_instance: String,
    pub driver_kind: String,
    pub driver_resource_id: String,
    pub authority: Option<RuntimeCleanupAuthority>,
}

/// Whether a reported resource belongs to this exact invocation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeResourceDisposition {
    Owned,
    NonOwned,
}

/// One deterministic cleanup report entry.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeOwnedResource {
    pub kind: RuntimeResourceKind,
    pub engine_name: String,
    pub immutable_id: Option<String>,
    pub disposition: RuntimeResourceDisposition,
    pub reason: Option<String>,
}

/// Machine-recoverable result of an exact-identity cleanup attempt.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeCleanupReport {
    pub deleted: Vec<RuntimeOwnedResource>,
    pub preserved: Vec<RuntimeOwnedResource>,
    pub remaining: Vec<RuntimeOwnedResource>,
}

/// Cleanup failure that retains the exact recovery report.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RuntimeCleanupFailure {
    pub error: RepoboxError,
    pub report: RuntimeCleanupReport,
}

impl RuntimeCleanupAuthority {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1
            || self.ownership_projection_sha256.len() != 64
            || !self
                .ownership_projection_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(cleanup_identity_ambiguous("cleanup authority is malformed"));
        }
        let mut previous = None;
        for external in &self.declared_externals {
            if matches!(external.kind, RuntimeResourceKind::Container)
                || !valid_runtime_token(&external.engine_name)
                || previous.is_some_and(|value| value >= external)
            {
                return Err(cleanup_identity_ambiguous(
                    "cleanup authority contains an invalid or duplicate external resource",
                ));
            }
            previous = Some(external);
        }
        Ok(())
    }
}

impl RuntimeCleanupIdentity {
    pub fn new(
        invocation_id: &str,
        runtime_instance: impl Into<String>,
        driver_kind: impl Into<String>,
        driver_resource_id: impl Into<String>,
        authority: Option<RuntimeCleanupAuthority>,
    ) -> Result<Self> {
        let identity = Self {
            invocation_id: invocation_id
                .parse()
                .map_err(|_| cleanup_identity_ambiguous("cleanup invocation UUID is malformed"))?,
            runtime_instance: runtime_instance.into(),
            driver_kind: driver_kind.into(),
            driver_resource_id: driver_resource_id.into(),
            authority,
        };
        identity.validate()?;
        Ok(identity)
    }

    pub fn validate(&self) -> Result<()> {
        if self.invocation_id.is_nil()
            || !valid_runtime_token(&self.runtime_instance)
            || !valid_runtime_token(&self.driver_kind)
            || !valid_runtime_token(&self.driver_resource_id)
        {
            return Err(cleanup_identity_ambiguous("cleanup identity is malformed"));
        }
        if let Some(authority) = &self.authority {
            authority.validate()?;
        }
        Ok(())
    }
}

impl RuntimeOwnedResource {
    pub fn validate(&self) -> Result<()> {
        if !valid_runtime_token(&self.engine_name)
            || self
                .immutable_id
                .as_deref()
                .is_some_and(|value| !valid_runtime_token(value))
            || self.reason.as_deref().is_some_and(str::is_empty)
        {
            return Err(cleanup_identity_ambiguous(
                "cleanup report contains a malformed resource",
            ));
        }
        match (self.kind, self.disposition, self.immutable_id.as_deref()) {
            (RuntimeResourceKind::Volume, _, None)
            | (RuntimeResourceKind::Container | RuntimeResourceKind::Network, _, Some(_)) => {}
            _ => {
                return Err(cleanup_identity_ambiguous(
                    "cleanup report contains invalid immutable resource authority",
                ));
            }
        }
        Ok(())
    }
}

impl RuntimeCleanupReport {
    pub fn validate(&self) -> Result<()> {
        for resources in [&self.deleted, &self.preserved, &self.remaining] {
            let mut previous = None;
            for resource in resources {
                resource.validate()?;
                let key = (
                    resource.kind,
                    resource.engine_name.as_str(),
                    resource.immutable_id.as_deref(),
                    resource.disposition,
                );
                if previous.is_some_and(|value| value >= key) {
                    return Err(cleanup_identity_ambiguous(
                        "cleanup report resources are not deterministic and unique",
                    ));
                }
                previous = Some(key);
            }
        }
        Ok(())
    }
}

fn valid_runtime_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/".contains(&byte))
}

pub fn cleanup_identity_ambiguous(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Conflict,
        "compose_cleanup_identity_ambiguous",
        message,
    )
    .with_suggestion(
        "Inspect the durable cleanup identity and same-project resources; never retry destructively unchanged.",
    )
}

/// Object-safe process-owned destructive-cleanup extension.
#[async_trait]
pub trait RuntimeCleanupDriver: RuntimeLogDriver {
    async fn cleanup(
        &self,
        identity: &RuntimeCleanupIdentity,
        cancellation: &OperationCancellation,
    ) -> std::result::Result<RuntimeCleanupReport, RuntimeCleanupFailure>;
}

/// Selects how Repobox controls a child process during interruption and cleanup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeChildControl {
    /// Kill the child immediately rather than attempting a graceful interrupt.
    Immediate,
    /// Keep an interactive native child in the caller's foreground process group.
    NativeForeground,
    /// Place a native child in an isolated process group controlled by Repobox.
    NativeIsolated,
}

/// Proof of how an interrupt reached a managed child.
///
/// Callers can request forwarding through [`Self::FORWARD`]. The
/// foreground-already-signaled proof is intentionally issued only by this crate after its
/// terminal signal future completes, so callers cannot accidentally skip signal delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InterruptDelivery(InterruptDeliveryKind);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InterruptDeliveryKind {
    Forward,
    ForegroundAlreadySignaled,
}

impl InterruptDelivery {
    /// Repobox must forward the interrupt to the managed child.
    pub const FORWARD: Self = Self(InterruptDeliveryKind::Forward);

    fn foreground_already_signaled() -> Self {
        Self(InterruptDeliveryKind::ForegroundAlreadySignaled)
    }
}

impl RuntimeChildControl {
    /// Returns whether the child is isolated into its own process group.
    pub fn isolates_process_group(self) -> bool {
        matches!(self, Self::NativeIsolated)
    }

    /// Returns whether this platform and control mode support graceful interruption.
    pub fn supports_graceful_interrupt(self) -> bool {
        cfg!(unix) && !matches!(self, Self::Immediate)
    }
}

/// Chooses native child control from the human-interaction and output modes.
pub fn native_child_control(interactive: bool, structured_output: bool) -> RuntimeChildControl {
    if interactive && !structured_output {
        RuntimeChildControl::NativeForeground
    } else {
        RuntimeChildControl::NativeIsolated
    }
}

/// Returns whether a native child should inherit the caller's standard input.
pub fn native_inherits_stdin(interactive: bool, structured_output: bool) -> bool {
    interactive && !structured_output
}

/// Applies the process-group behavior required by the selected native control mode.
#[cfg(unix)]
pub fn configure_native_process_group(command: &mut Command, control: RuntimeChildControl) {
    if control.isolates_process_group() {
        command.process_group(0);
    }
}

/// A cloneable cancellation signal shared by an operation and its child processes.
#[derive(Clone, Debug)]
pub struct OperationCancellation {
    sender: watch::Sender<bool>,
}

impl Default for OperationCancellation {
    fn default() -> Self {
        let (sender, _) = watch::channel(false);
        Self { sender }
    }
}

impl OperationCancellation {
    /// Requests cooperative cancellation.
    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }

    /// Returns whether cancellation has already been requested.
    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }

    /// Waits until cancellation is requested.
    pub async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            return;
        }
        while receiver.changed().await.is_ok() {
            if *receiver.borrow_and_update() {
                return;
            }
        }
    }

    /// Returns the stable interruption error when cancellation was requested.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(operation_interrupted())
        } else {
            Ok(())
        }
    }
}

/// Builds the stable diagnostic for a cooperatively interrupted operation.
pub fn operation_interrupted() -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "operation_interrupted",
        "the operation was interrupted after its latest durable checkpoint; cleanup completed",
    )
    .with_suggestion("Run `repobox job view latest --json`, then resume the exact job UUID.")
}

/// Owns a Tokio child and guarantees best-effort cleanup if it is dropped while active.
pub struct ManagedRuntimeChild {
    child: Child,
    #[cfg(unix)]
    process_group: Option<nix::unistd::Pid>,
    control: RuntimeChildControl,
    active: bool,
}

impl ManagedRuntimeChild {
    /// Starts managing a spawned child under the requested control policy.
    ///
    /// On Unix, native control modes are accepted only when the child's actual process group
    /// matches the requested policy. This fail-closed validation prevents a caller from claiming
    /// isolated cleanup for an unisolated child or foreground delivery for an isolated child.
    pub async fn new(child: Child, control: RuntimeChildControl) -> Result<Self> {
        #[cfg(unix)]
        let process_group = control
            .isolates_process_group()
            .then(|| child.id())
            .flatten()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw);
        let managed = Self {
            child,
            #[cfg(unix)]
            process_group,
            control,
            active: true,
        };
        if let Err(error) = managed.validate_control_policy() {
            return Err(managed.reject_invalid_control_policy(error).await);
        }
        Ok(managed)
    }

    async fn reject_invalid_control_policy(
        mut self,
        validation_error: RepoboxError,
    ) -> RepoboxError {
        #[cfg(unix)]
        let actual_isolated_group = self
            .child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw)
            .and_then(|pid| {
                nix::unistd::getpgid(Some(pid))
                    .ok()
                    .filter(|actual_group| *actual_group == pid)
            });
        #[cfg(unix)]
        let signal_result = if let Some(group) = actual_isolated_group {
            match nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
                Err(error) => Err(std::io::Error::from_raw_os_error(error as i32)),
            }
        } else {
            self.start_kill_child_only()
        };
        #[cfg(not(unix))]
        let signal_result = self.start_kill_child_only();

        let wait_result = self.child.wait().await;
        if wait_result.is_ok() {
            self.active = false;
            #[cfg(unix)]
            {
                self.process_group = None;
            }
        }
        match (signal_result, wait_result) {
            (Ok(()), Ok(_)) => validation_error,
            (signal, wait) => native_runtime_cleanup_incomplete(
                format!(
                    "{}; invalid-policy cleanup failed (signal: {}; reap: {})",
                    validation_error.message,
                    cleanup_result_label(signal),
                    cleanup_result_label(wait.map(|_| ())),
                ),
                "the rejected child or its descendants may remain",
            ),
        }
    }

    fn start_kill_child_only(&mut self) -> std::io::Result<()> {
        match self.child.start_kill() {
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            result => result,
        }
    }

    #[cfg(unix)]
    fn validate_control_policy(&self) -> Result<()> {
        if self.control == RuntimeChildControl::Immediate {
            return Ok(());
        }
        let Some(pid) = self
            .child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw)
        else {
            return Err(native_runtime_cleanup_incomplete(
                "managed child has no valid process identity",
                "the requested process-group policy could not be confirmed",
            ));
        };
        let actual_group = nix::unistd::getpgid(Some(pid)).map_err(|error| {
            native_runtime_cleanup_incomplete(
                format!("failed to inspect managed child process group: {error}"),
                "the requested process-group policy could not be confirmed",
            )
        })?;
        let expected_group = match self.control {
            RuntimeChildControl::NativeIsolated => pid,
            RuntimeChildControl::NativeForeground => nix::unistd::getpgrp(),
            RuntimeChildControl::Immediate => unreachable!("handled above"),
        };
        if actual_group != expected_group {
            return Err(native_runtime_cleanup_incomplete(
                format!(
                    "managed child process group {actual_group} does not match expected group {expected_group} for {:?}",
                    self.control
                ),
                "the requested process-group policy was rejected before supervision",
            ));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn validate_control_policy(&self) -> Result<()> {
        Ok(())
    }

    /// Takes the child's piped standard output, if configured and not already taken.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Takes the child's piped standard error, if configured and not already taken.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Returns the validated policy controlling interruption and cleanup.
    pub fn control(&self) -> RuntimeChildControl {
        self.control
    }

    /// Waits for the child and marks it inactive so dropping the wrapper does not signal it.
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        self.active = false;
        #[cfg(unix)]
        {
            self.process_group = None;
        }
        Ok(status)
    }

    #[cfg(unix)]
    fn signal_process_group(&self, signal: nix::sys::signal::Signal) -> std::io::Result<()> {
        let Some(process_group) = self.process_group else {
            return Ok(());
        };
        match nix::sys::signal::killpg(process_group, signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(error) => Err(std::io::Error::from_raw_os_error(error as i32)),
        }
    }

    #[cfg(unix)]
    fn signal_child(&self, signal: nix::sys::signal::Signal) -> std::io::Result<()> {
        let Some(pid) = self
            .child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw)
        else {
            return Ok(());
        };
        match nix::sys::signal::kill(pid, signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(error) => Err(std::io::Error::from_raw_os_error(error as i32)),
        }
    }

    fn send_graceful_interrupt(&mut self) -> std::io::Result<bool> {
        if !self.control.supports_graceful_interrupt() {
            self.child.start_kill()?;
            return Ok(false);
        }
        #[cfg(unix)]
        {
            match self.control {
                RuntimeChildControl::NativeIsolated => {
                    self.signal_process_group(nix::sys::signal::Signal::SIGINT)?;
                    return Ok(true);
                }
                RuntimeChildControl::NativeForeground => {
                    self.signal_child(nix::sys::signal::Signal::SIGINT)?;
                    return Ok(true);
                }
                RuntimeChildControl::Immediate => {}
            }
        }
        debug_assert!(!self.control.supports_graceful_interrupt());
        self.child.start_kill()?;
        Ok(false)
    }

    fn start_kill(&mut self) -> std::io::Result<()> {
        #[cfg(unix)]
        if self.control.isolates_process_group() {
            self.signal_process_group(nix::sys::signal::Signal::SIGKILL)?;
        }
        match self.child.start_kill() {
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
            result => result,
        }
    }
}

impl Drop for ManagedRuntimeChild {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(unix)]
        if self.control.isolates_process_group() {
            let _ = self.signal_process_group(nix::sys::signal::Signal::SIGKILL);
        }
        let _ = self.child.start_kill();
    }
}

/// Gracefully interrupts a child, then force-stops it after the existing shutdown deadline.
pub async fn stop_interrupted_runtime(
    child: &mut ManagedRuntimeChild,
    delivery: InterruptDelivery,
) -> Result<(std::process::ExitStatus, bool)> {
    let control = child.control;
    let graceful = match delivery.0 {
        InterruptDeliveryKind::Forward => child.send_graceful_interrupt().map_err(|error| {
            native_runtime_cleanup_io_error(control, "deliver interrupt", error)
        })?,
        InterruptDeliveryKind::ForegroundAlreadySignaled => {
            assert_eq!(child.control, RuntimeChildControl::NativeForeground);
            true
        }
    };
    if graceful {
        if let Ok(status) =
            tokio::time::timeout(NATIVE_RUNTIME_SHUTDOWN_GRACE_PERIOD, child.wait()).await
        {
            return status
                .map(|status| (status, false))
                .map_err(|error| native_runtime_cleanup_io_error(control, "reap child", error));
        }
        child
            .start_kill()
            .map_err(|error| native_runtime_cleanup_io_error(control, "force-stop child", error))?;
        let status = child.wait().await.map_err(|error| {
            native_runtime_cleanup_io_error(control, "reap forced child", error)
        })?;
        return Ok((status, true));
    }
    let status = child
        .wait()
        .await
        .map_err(|error| native_runtime_cleanup_io_error(control, "reap child", error))?;
    Ok((status, false))
}

async fn foreground_ctrl_c(control: RuntimeChildControl) -> std::io::Result<()> {
    if control == RuntimeChildControl::NativeForeground {
        tokio::signal::ctrl_c().await
    } else {
        std::future::pending::<std::io::Result<()>>().await
    }
}

/// Waits for a native child while handling terminal and cooperative cancellation.
pub async fn wait_native_runtime_child(
    child: Child,
    cancellation: &OperationCancellation,
    control: RuntimeChildControl,
) -> Result<(std::process::ExitStatus, bool)> {
    wait_native_managed_runtime_child(
        ManagedRuntimeChild::new(child, control).await?,
        cancellation,
    )
    .await
}

/// Waits for an existing validated native child while handling terminal and cooperative
/// cancellation.
pub async fn wait_native_managed_runtime_child(
    mut child: ManagedRuntimeChild,
    cancellation: &OperationCancellation,
) -> Result<(std::process::ExitStatus, bool)> {
    let control = child.control();
    let foreground_signal = foreground_ctrl_c(control);
    tokio::pin!(foreground_signal);
    tokio::select! {
        biased;
        signal = &mut foreground_signal => {
            signal.map_err(|error| {
                native_runtime_cleanup_io_error(control, "observe foreground Ctrl-C", error)
            })?;
            let (status, forced) = stop_interrupted_runtime(
                &mut child,
                InterruptDelivery::foreground_already_signaled(),
            ).await?;
            if forced {
                return Err(native_runtime_forced_cleanup_incomplete(control));
            }
            Ok((status, true))
        }
        () = cancellation.cancelled() => {
            let delivery = if control == RuntimeChildControl::NativeForeground {
                match tokio::time::timeout(
                    FOREGROUND_SIGNAL_PROPAGATION_GRACE_PERIOD,
                    &mut foreground_signal,
                ).await {
                    Ok(signal) => {
                        signal.map_err(|error| {
                            native_runtime_cleanup_io_error(
                                control,
                                "observe foreground Ctrl-C",
                                error,
                            )
                        })?;
                        InterruptDelivery::foreground_already_signaled()
                    }
                    Err(_) => InterruptDelivery::FORWARD,
                }
            } else {
                InterruptDelivery::FORWARD
            };
            let (status, forced) =
                stop_interrupted_runtime(&mut child, delivery).await?;
            if forced {
                return Err(native_runtime_forced_cleanup_incomplete(control));
            }
            Ok((status, true))
        }
        status = child.wait() => {
            let status = status?;
            let interrupted = native_foreground_status_was_interrupted(status, control);
            Ok((status, interrupted))
        },
    }
}

fn native_foreground_status_was_interrupted(
    status: std::process::ExitStatus,
    control: RuntimeChildControl,
) -> bool {
    if control != RuntimeChildControl::NativeForeground {
        return false;
    }
    #[cfg(unix)]
    {
        status.signal() == Some(nix::libc::SIGINT) || status.code() == Some(128 + nix::libc::SIGINT)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Builds the stable diagnostic for an I/O failure during native runtime cleanup.
pub fn native_runtime_cleanup_io_error(
    control: RuntimeChildControl,
    action: &str,
    error: std::io::Error,
) -> RepoboxError {
    let cleanup_target = if cfg!(unix) && control.isolates_process_group() {
        "isolated process-group cleanup"
    } else {
        "child-process cleanup"
    };
    native_runtime_cleanup_incomplete(
        format!("failed to {action} during interruption: {error}"),
        format!("{cleanup_target} could not be confirmed"),
    )
}

/// Builds the stable diagnostic emitted when forced native cleanup was required.
pub fn native_runtime_forced_cleanup_incomplete(control: RuntimeChildControl) -> RepoboxError {
    let forced_cleanup = if cfg!(unix) && control.isolates_process_group() {
        "its process group was killed"
    } else {
        "the child process was killed"
    };
    native_runtime_cleanup_incomplete(
        format!(
            "native runtime did not exit within {} seconds",
            NATIVE_RUNTIME_SHUTDOWN_GRACE_PERIOD.as_secs()
        ),
        forced_cleanup,
    )
}

/// Builds the stable diagnostic for native cleanup that could not be confirmed complete.
pub fn native_runtime_cleanup_incomplete(
    detail: impl std::fmt::Display,
    cleanup_outcome: impl std::fmt::Display,
) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "native_runtime_cleanup_incomplete",
        format!("{detail}; {cleanup_outcome}, and independently detached descendants may remain"),
    )
    .with_suggestion(
        "Inspect the native command's descendants and listening ports before running Repobox again.",
    )
}

fn cleanup_result_label(result: std::io::Result<()>) -> String {
    match result {
        Ok(()) => "ok".to_owned(),
        Err(error) => error.to_string(),
    }
}

/// Waits for an optional cooperative-cancellation signal forever when none is supplied.
pub async fn cancellation_requested(cancellation: Option<&OperationCancellation>) {
    if let Some(cancellation) = cancellation {
        cancellation.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    #[cfg(target_os = "linux")]
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    #[cfg(unix)]
    use tokio::process::Command;

    #[cfg(unix)]
    use super::stop_interrupted_runtime;
    use super::{
        InterruptDelivery, ManagedRuntimeChild, NATIVE_LOG_MAX_LINE_BYTES, NativeControlDriver,
        NativeControlIdentity, NativeControlRequest, NativeControlResponse, NativeLogAssembler,
        NativeLogRing, NativeLogStream, NativeRetentionCounters, OperationCancellation,
        RuntimeChildControl, RuntimeCleanupDriver, RuntimeCleanupFailure, RuntimeCleanupIdentity,
        RuntimeCleanupReport, RuntimeLogDriver, RuntimeLogOptions, RuntimeLogStream,
        native_child_control, native_inherits_stdin, native_runtime_cleanup_io_error,
    };
    #[cfg(target_os = "linux")]
    use super::{configure_native_process_group, wait_native_runtime_child};
    use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeStatus};
    use repobox_core::{ErrorKind, RepoboxError, Result};

    #[test]
    fn overlong_native_lines_discard_raw_prefix_before_redaction() {
        let mut redactor = repobox_core::redaction::SecretRedactor::default();
        redactor.add("split-secret-value");
        let mut assembler = NativeLogAssembler::default();
        let mut ring = NativeLogRing::default();
        let mut line = vec![b'x'; NATIVE_LOG_MAX_LINE_BYTES - 6];
        line.extend_from_slice(b"split-");
        assembler.ingest(NativeLogStream::Stdout, &line, &redactor, &mut ring);
        assembler.ingest(
            NativeLogStream::Stdout,
            b"secret-value\n",
            &redactor,
            &mut ring,
        );
        let retained = ring.tail(1);
        assert_eq!(retained[0].line, "[TRUNCATED]");
        assert_eq!(ring.counters().truncated_records, 1);
    }

    #[test]
    fn redacted_native_line_truncation_uses_a_utf8_boundary() {
        let mut redactor = repobox_core::redaction::SecretRedactor::default();
        redactor.add("a");
        let input = format!("{}{}💥", "a".repeat(1_600), "b".repeat(382));
        let mut ring = NativeLogRing::default();
        ring.push_redacted(NativeLogStream::Stdout, input.as_bytes(), &redactor, false);
        let retained = ring.tail(1);
        assert!(retained[0].line.len() <= NATIVE_LOG_MAX_LINE_BYTES);
        assert!(retained[0].line.is_char_boundary(retained[0].line.len()));
    }

    #[derive(Default)]
    struct FakeLogDriver;

    #[derive(Default)]
    struct FakeNativeLogDriver {
        workload: Mutex<Option<ManagedRuntimeChild>>,
    }

    #[async_trait::async_trait]
    impl RuntimeDriver for FakeLogDriver {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn detect(&self, _repository: &Path) -> Result<RuntimeDetection> {
            Ok(RuntimeDetection::default())
        }

        async fn status(&self) -> Result<RuntimeStatus> {
            Ok(RuntimeStatus {
                running: false,
                services: Vec::new(),
            })
        }

        async fn start(
            &self,
            _environment: &BTreeMap<String, String>,
            _detach: bool,
        ) -> Result<()> {
            Ok(())
        }

        async fn stop(&self) -> Result<()> {
            Ok(())
        }

        async fn restart(&self, _service: Option<&str>) -> Result<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl RuntimeLogDriver for FakeLogDriver {
        async fn take_log_stream(&self, _options: &RuntimeLogOptions) -> Result<RuntimeLogStream> {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "fake_log_unavailable",
                "the fake driver has no process",
            ))
        }
    }

    #[async_trait::async_trait]
    impl RuntimeCleanupDriver for FakeLogDriver {
        async fn cleanup(
            &self,
            _identity: &RuntimeCleanupIdentity,
            _cancellation: &OperationCancellation,
        ) -> std::result::Result<RuntimeCleanupReport, RuntimeCleanupFailure> {
            Ok(RuntimeCleanupReport::default())
        }
    }

    #[async_trait::async_trait]
    impl NativeControlDriver for FakeLogDriver {
        async fn native_control(
            &self,
            _identity: &NativeControlIdentity,
            _request: &NativeControlRequest,
        ) -> Result<NativeControlResponse> {
            Ok(NativeControlResponse::Status {
                phase: "exited".to_owned(),
                pid: None,
                process_start_identity: None,
                retention: NativeRetentionCounters::default(),
            })
        }
    }

    #[async_trait::async_trait]
    impl RuntimeDriver for FakeNativeLogDriver {
        fn name(&self) -> &'static str {
            "native"
        }

        async fn detect(&self, _repository: &Path) -> Result<RuntimeDetection> {
            Ok(RuntimeDetection::default())
        }

        async fn status(&self) -> Result<RuntimeStatus> {
            Ok(RuntimeStatus {
                running: self.workload.lock().unwrap().is_some(),
                services: Vec::new(),
            })
        }

        async fn start(
            &self,
            _environment: &BTreeMap<String, String>,
            _detach: bool,
        ) -> Result<()> {
            let child = tokio::process::Command::new("rustc")
                .arg("--version")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let child = ManagedRuntimeChild::new(child, RuntimeChildControl::Immediate).await?;
            *self.workload.lock().unwrap() = Some(child);
            Ok(())
        }

        async fn stop(&self) -> Result<()> {
            Ok(())
        }

        async fn restart(&self, _service: Option<&str>) -> Result<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl RuntimeLogDriver for FakeNativeLogDriver {
        async fn take_log_stream(&self, _options: &RuntimeLogOptions) -> Result<RuntimeLogStream> {
            let child = self.workload.lock().unwrap().take().ok_or_else(|| {
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "native_log_stream_already_taken",
                    "the native workload log stream was already transferred",
                )
                .with_suggestion("Start a new native workload before requesting another stream.")
            })?;
            Ok(RuntimeLogStream::from_managed(
                child,
                false,
                "native",
                "native_runtime_failed",
                "native runtime",
            ))
        }
    }

    #[test]
    fn runtime_log_driver_is_object_safe() {
        let driver: Box<dyn RuntimeLogDriver> = Box::new(FakeLogDriver);
        assert_eq!(driver.instance(), "fake");
    }

    #[test]
    fn runtime_cleanup_extension_is_object_safe() {
        let driver: Box<dyn RuntimeCleanupDriver> = Box::new(FakeLogDriver);
        assert_eq!(driver.instance(), "fake");
    }

    #[test]
    fn native_control_extension_is_object_safe() {
        let driver: Box<dyn NativeControlDriver> = Box::new(FakeLogDriver);
        assert_eq!(driver.instance(), "fake");
    }

    #[tokio::test]
    async fn native_log_lifecycle_transfers_the_workload_child_once() {
        let driver = FakeNativeLogDriver::default();
        driver.start(&BTreeMap::new(), false).await.unwrap();
        let options = RuntimeLogOptions {
            service: None,
            follow: true,
            tail: 200,
        };

        let mut stream = driver.take_log_stream(&options).await.unwrap();
        let error = driver.take_log_stream(&options).await.err().unwrap();
        assert_eq!(error.code, "native_log_stream_already_taken");
        assert!(error.suggestion.is_some());
        stream.wait().await.unwrap();
    }

    #[tokio::test]
    async fn log_stream_releases_driver_reservation_on_drop() {
        let released = Arc::new(AtomicBool::new(false));
        let release_flag = Arc::clone(&released);
        let child = tokio::process::Command::new("rustc")
            .arg("--version")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let stream = RuntimeLogStream::new(
            child,
            RuntimeChildControl::Immediate,
            false,
            "test",
            "test_logs_failed",
            "test logs",
        )
        .await
        .unwrap()
        .with_release_on_drop(move || release_flag.store(true, Ordering::SeqCst));

        drop(stream);
        assert!(released.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn reaped_log_stream_releases_reservation_while_retained() {
        let releases = Arc::new(AtomicUsize::new(0));
        let release_count = Arc::clone(&releases);
        let child = tokio::process::Command::new("rustc")
            .arg("--version")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let child = ManagedRuntimeChild::new(child, RuntimeChildControl::Immediate)
            .await
            .unwrap();
        let mut stream =
            RuntimeLogStream::from_managed(child, false, "test", "test_logs_failed", "test logs")
                .with_release_on_drop(move || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                });

        stream.wait().await.unwrap();
        assert_eq!(releases.load(Ordering::SeqCst), 1);
        assert_eq!(stream.diagnostic_service, "test");
        drop(stream);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn interactive_native_human_output_stays_in_foreground_process_group() {
        assert_eq!(
            native_child_control(true, false),
            RuntimeChildControl::NativeForeground
        );
        assert_eq!(
            native_child_control(true, true),
            RuntimeChildControl::NativeIsolated
        );
        assert_eq!(
            native_child_control(false, false),
            RuntimeChildControl::NativeIsolated
        );
        assert!(native_inherits_stdin(true, false));
        assert!(!native_inherits_stdin(false, false));
        assert!(!native_inherits_stdin(true, true));
    }

    #[test]
    fn child_control_graceful_signal_capability_is_platform_accurate() {
        assert!(!RuntimeChildControl::Immediate.supports_graceful_interrupt());
        assert_eq!(
            RuntimeChildControl::NativeForeground.supports_graceful_interrupt(),
            cfg!(unix)
        );
        assert_eq!(
            RuntimeChildControl::NativeIsolated.supports_graceful_interrupt(),
            cfg!(unix)
        );
    }

    #[test]
    fn native_interruption_io_failure_preserves_cleanup_diagnostic() {
        let error = native_runtime_cleanup_io_error(
            RuntimeChildControl::NativeIsolated,
            "reap forced child",
            std::io::Error::other("waitpid failed"),
        );

        assert_eq!(error.code, "native_runtime_cleanup_incomplete");
        assert!(error.message.contains("reap forced child"));
        assert!(error.message.contains("waitpid failed"));
        assert!(error.message.contains("cleanup could not be confirmed"));
    }

    #[test]
    fn public_api_supports_binary_consumers() {
        let cancellation = OperationCancellation::default();
        cancellation.check().unwrap();
        cancellation.cancel();
        let error = cancellation.check().unwrap_err();
        assert_eq!(error.code, "operation_interrupted");
        assert!(error.suggestion.is_some());

        let _: fn(&mut ManagedRuntimeChild) -> Option<tokio::process::ChildStdout> =
            ManagedRuntimeChild::take_stdout;
        let _: fn(&mut ManagedRuntimeChild) -> Option<tokio::process::ChildStderr> =
            ManagedRuntimeChild::take_stderr;
        let _: fn(
            ManagedRuntimeChild,
            bool,
            &'static str,
            &'static str,
            &'static str,
        ) -> RuntimeLogStream = RuntimeLogStream::from_managed;
        let _ = super::wait_native_managed_runtime_child;
        let _ = InterruptDelivery::FORWARD;
    }

    #[tokio::test]
    async fn managed_native_wait_consumes_and_reaps_existing_owner() {
        let child = tokio::process::Command::new("rustc")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let child = ManagedRuntimeChild::new(child, RuntimeChildControl::Immediate)
            .await
            .unwrap();
        let cancellation = OperationCancellation::default();

        let (status, interrupted) = super::wait_native_managed_runtime_child(child, &cancellation)
            .await
            .unwrap();

        assert!(status.success());
        assert!(!interrupted);
    }

    #[tokio::test]
    async fn raw_and_managed_native_waits_preserve_exit_semantics() {
        let raw_child = tokio::process::Command::new("rustc")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let managed_child = tokio::process::Command::new("rustc")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let managed_child = ManagedRuntimeChild::new(managed_child, RuntimeChildControl::Immediate)
            .await
            .unwrap();
        let cancellation = OperationCancellation::default();

        let raw = super::wait_native_runtime_child(
            raw_child,
            &cancellation,
            RuntimeChildControl::Immediate,
        )
        .await
        .unwrap();
        let managed = super::wait_native_managed_runtime_child(managed_child, &cancellation)
            .await
            .unwrap();

        assert_eq!(raw.0.success(), managed.0.success());
        assert_eq!(raw.1, managed.1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_native_wait_preserves_cancellation_cleanup() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]).kill_on_drop(true);
        let child = command.spawn().unwrap();
        let child = ManagedRuntimeChild::new(child, RuntimeChildControl::Immediate)
            .await
            .unwrap();
        let cancellation = OperationCancellation::default();
        cancellation.cancel();

        let (status, interrupted) = super::wait_native_managed_runtime_child(child, &cancellation)
            .await
            .unwrap();

        assert!(!status.success());
        assert!(interrupted);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn isolated_control_rejects_unisolated_child() {
        let mut command = Command::new("sleep");
        command.arg("30").kill_on_drop(true);
        let child = command.spawn().unwrap();

        let error = ManagedRuntimeChild::new(child, RuntimeChildControl::NativeIsolated)
            .await
            .err()
            .expect("an unisolated child must not be managed as an isolated process group");

        assert_eq!(error.code, "native_runtime_cleanup_incomplete");
        assert!(error.message.contains("does not match expected group"));
        assert!(error.suggestion.is_some());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_control_rejects_isolated_child() {
        let mut command = Command::new("sleep");
        command.arg("30").kill_on_drop(true);
        configure_native_process_group(&mut command, RuntimeChildControl::NativeIsolated);
        let child = command.spawn().unwrap();
        let child_pid = nix::unistd::Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());

        let error = ManagedRuntimeChild::new(child, RuntimeChildControl::NativeForeground)
            .await
            .err()
            .expect("an isolated child must not be managed as a foreground child");

        assert_eq!(error.code, "native_runtime_cleanup_incomplete");
        assert!(error.message.contains("does not match expected group"));
        assert!(error.suggestion.is_some());
        assert_eq!(
            nix::sys::signal::kill(child_pid, None),
            Err(nix::errno::Errno::ESRCH),
            "rejected isolated child was not killed and reaped"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn immediate_child_remains_a_valid_bounded_log_follower_lifecycle() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30"]).kill_on_drop(true);
        let child = command.spawn().unwrap();
        let mut child = ManagedRuntimeChild::new(child, RuntimeChildControl::Immediate)
            .await
            .unwrap();

        let (status, forced) = stop_interrupted_runtime(&mut child, InterruptDelivery::FORWARD)
            .await
            .unwrap();

        assert!(!status.success());
        assert!(!forced);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn interactive_native_child_inherits_callers_process_group() {
        let control = native_child_control(true, false);
        let mut command = Command::new("sleep");
        command
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        configure_native_process_group(&mut command, control);
        let mut child = command.spawn().unwrap();
        let child_pid = nix::unistd::Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());

        assert_eq!(
            nix::unistd::getpgid(Some(child_pid)).unwrap(),
            nix::unistd::getpgrp(),
            "interactive native child must share the caller's foreground-capable process group"
        );

        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_native_sigint_exit_is_a_clean_interruption() {
        let control = RuntimeChildControl::NativeForeground;
        let mut command = Command::new("sh");
        command
            .args(["-c", "kill -INT $$"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        configure_native_process_group(&mut command, control);
        let child = command.spawn().unwrap();
        let cancellation = OperationCancellation::default();

        let (status, interrupted) = tokio::time::timeout(Duration::from_secs(2), async move {
            wait_native_runtime_child(child, &cancellation, control).await
        })
        .await
        .expect("SIGINT-exited child should be reaped promptly")
        .unwrap();

        assert!(!status.success());
        assert!(interrupted);
    }

    #[cfg(target_os = "linux")]
    async fn assert_native_interrupt_cleans_detached_descendant(control: RuntimeChildControl) {
        let temp = tempfile::tempdir().unwrap();
        let pid_path = temp.path().join("detached.pid");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "detached=; \
                 cleanup() { kill \"$detached\" 2>/dev/null || true; \
                 wait \"$detached\" 2>/dev/null || true; exit 0; }; \
                 trap cleanup INT TERM; \
                 setsid sleep 30 & detached=$!; \
                 printf '%s' \"$detached\" > \"$1.tmp\"; \
                 mv \"$1.tmp\" \"$1\"; \
                 wait \"$detached\"",
                "sh",
            ])
            .arg(&pid_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        configure_native_process_group(&mut command, control);
        let child = command.spawn().unwrap();
        let cancellation = OperationCancellation::default();
        let operation_cancellation = cancellation.clone();
        let wait = tokio::spawn(async move {
            wait_native_runtime_child(child, &operation_cancellation, control).await
        });
        for _ in 0..100 {
            if pid_path.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let detached_pid = std::fs::read_to_string(&pid_path)
            .unwrap()
            .parse::<i32>()
            .unwrap();

        cancellation.cancel();
        // `wait_native_runtime_child` owns the production cleanup deadline.
        // A shorter test-only timeout makes this process-scheduling assertion
        // flaky on contended CI runners without testing a real contract.
        let (_, interrupted) = wait.await.unwrap().unwrap();

        assert!(interrupted);
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(detached_pid), None),
            Err(nix::errno::Errno::ESRCH),
            "native wrapper left its detached descendant running"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn isolated_native_interrupt_allows_parent_to_clean_detached_descendant() {
        assert_native_interrupt_cleans_detached_descendant(RuntimeChildControl::NativeIsolated)
            .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_native_interrupt_allows_parent_to_clean_detached_descendant() {
        assert_native_interrupt_cleans_detached_descendant(RuntimeChildControl::NativeForeground)
            .await;
    }
}
