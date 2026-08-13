//! Reusable child-process supervision and cooperative cancellation for Repobox runtimes.

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::time::Duration;

use repobox_core::{ErrorKind, RepoboxError, Result};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::watch;

const NATIVE_RUNTIME_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);
const FOREGROUND_SIGNAL_PROPAGATION_GRACE_PERIOD: Duration = Duration::from_millis(50);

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

/// Describes whether Repobox still needs to deliver an interrupt to a child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptDelivery {
    /// Repobox must forward the interrupt to the managed child.
    Forward,
    /// The terminal already delivered the signal to the foreground child.
    ForegroundAlreadySignaled,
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
    pub fn new(child: Child, control: RuntimeChildControl) -> Self {
        #[cfg(unix)]
        let process_group = control
            .isolates_process_group()
            .then(|| child.id())
            .flatten()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw);
        Self {
            child,
            #[cfg(unix)]
            process_group,
            control,
            active: true,
        }
    }

    /// Takes the child's piped standard output, if configured and not already taken.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Takes the child's piped standard error, if configured and not already taken.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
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
    let graceful = match delivery {
        InterruptDelivery::Forward => child.send_graceful_interrupt().map_err(|error| {
            native_runtime_cleanup_io_error(control, "deliver interrupt", error)
        })?,
        InterruptDelivery::ForegroundAlreadySignaled => {
            debug_assert_eq!(child.control, RuntimeChildControl::NativeForeground);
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
    let mut child = ManagedRuntimeChild::new(child, control);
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
                InterruptDelivery::ForegroundAlreadySignaled,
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
                        InterruptDelivery::ForegroundAlreadySignaled
                    }
                    Err(_) => InterruptDelivery::Forward,
                }
            } else {
                InterruptDelivery::Forward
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
    #[cfg(target_os = "linux")]
    use std::process::Stdio;
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    use tokio::process::Command;

    use super::{
        ManagedRuntimeChild, OperationCancellation, RuntimeChildControl, native_child_control,
        native_inherits_stdin, native_runtime_cleanup_io_error,
    };
    #[cfg(target_os = "linux")]
    use super::{configure_native_process_group, wait_native_runtime_child};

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
