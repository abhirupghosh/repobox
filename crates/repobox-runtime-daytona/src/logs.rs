//! Hosted Daytona `stack logs`: the Daytona half of the log surface.
//!
//! The source table, the alias table and [`HostedLogOutcome`] are
//! provider-neutral and live in [`repobox_runtime_hosted::logs`] — the same 17
//! sources and 5 aliases the Modal path reads, reused unchanged, because what
//! they name is a property of the certified supervisor and not of a control
//! plane. What lives here is the one verb that drives Daytona's sidecar.
//!
//! The mechanism underneath differs from Modal's. There is no `sandbox.exec`
//! handle to stream from: a Daytona command that separates stdout from stderr
//! has to run inside a *session*, and the call that streams it
//! (`get_session_command_logs_async`) is a genuine coroutine even on the
//! synchronous client. Cancellation therefore also differs — closing this
//! host's stdin makes the sidecar `delete_session`, which is the call measured
//! to kill the running `tail`.

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

use repobox_runtime_hosted::logs::{HostedLogOutcome, hosted_log_path};
use repobox_runtime_hosted::record::HostedRecord;
use repobox_runtime_hosted::redact::redact_streamed_log_line;
use repobox_runtime_hosted::runtime::LogSink;

use crate::DaytonaRuntime;
use crate::sidecar::{invoke_streaming, sidecar_deadline};

impl DaytonaRuntime {
    /// Stream one hosted log source to `on_line`, already redacted.
    ///
    /// `follow` keeps the sidecar's stdin open as its cancel channel and drops
    /// the call deadline, because a follow is unbounded by construction. A
    /// bounded tail keeps the ordinary control-plane deadline.
    ///
    /// `interrupt` is how a follow ends. It is a parameter rather than "drop
    /// the future" because dropping would take the process-group kill path,
    /// which kills a `uv` on *this* host and does nothing at all to the `tail`
    /// running inside the sandbox.
    pub async fn stream_log_source<'a>(
        &'a self,
        record: &'a HostedRecord,
        source: &'a str,
        tail: usize,
        follow: bool,
        interrupt: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>,
        on_line: LogSink<'a>,
    ) -> Result<HostedLogOutcome> {
        // The record guard runs before the credential refusal: a reservation
        // that names no sandbox has no log surface whether or not a key is set,
        // and asking for one first would report the wrong missing thing.
        let Some(sandbox_id) = record
            .sandbox_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Err(StackErrorCode::HostedLogUnavailable.error(
                "the hosted Daytona record names no sandbox, so there is no log surface to read",
            ));
        };
        Self::require_api_key()?;
        let request = serde_json::json!({
            "sandbox_id": sandbox_id,
            "source": source,
            "tail": tail,
            "follow": follow,
        });
        let mut lines = 0_u64;
        let mut stream_errors = 0_u64;
        let mut exit_code = None;
        let mut eof_reported = false;
        let outcome = invoke_streaming(
            "logs",
            &request,
            follow,
            (!follow).then(|| sidecar_deadline("logs")),
            interrupt,
            |event| match event.get("event").and_then(serde_json::Value::as_str) {
                kind @ Some("line" | "stream_error") => {
                    if kind == Some("stream_error") {
                        stream_errors = stream_errors.saturating_add(1);
                    } else {
                        lines = lines.saturating_add(1);
                    }
                    let stream = event
                        .get("stream")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("stdout");
                    let raw = event
                        .get("line")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    on_line(stream, &redact_streamed_log_line(raw))
                }
                Some("eof") => {
                    eof_reported = true;
                    exit_code = event.get("returncode").and_then(serde_json::Value::as_i64);
                    Ok(())
                }
                _ => Ok(()),
            },
        )
        .await?;
        Ok(HostedLogOutcome {
            lines,
            stream_errors,
            exit_code,
            eof_reported,
            interrupted: outcome.interrupted,
        })
    }
}

/// The refusal for a log surface that could not be read.
pub fn hosted_log_unavailable(source: &str, exit_code: i64) -> repobox_core::RepoboxError {
    StackErrorCode::HostedLogUnavailable.error(format!(
        "reading `{}` in the hosted Daytona sandbox exited {exit_code}; the certified supervisor creates each log only when it starts that service, so this usually means the sandbox never got that far",
        hosted_log_path(source),
    ))
}

#[cfg(test)]
mod tests {
    use repobox_core::stack_errors::StackErrorCode;

    /// The library guard for a record that names no sandbox.
    ///
    /// Unreachable from the CLI, and kept because `stream_log_source` is public
    /// API of this crate: the alternative to the guard is an `unwrap` on
    /// somebody else's record, and a refusal nothing exercises is one that rots.
    #[tokio::test]
    async fn a_record_that_names_no_sandbox_is_refused_before_any_sidecar_spawns() {
        let directory = tempfile::tempdir().expect("temp workspace");
        // No `DAYTONA_API_KEY` is set, and none is needed: the guard returns
        // before the credential is asked for.
        let runtime = crate::DaytonaRuntime::for_workspace(
            directory.path().join("checkout"),
            uuid::Uuid::nil(),
            "feature/daytona",
            repobox_core::paths::RepoboxPaths {
                config_dir: directory.path().join("config"),
                state_dir: directory.path().join("state"),
                cache_dir: directory.path().join("cache"),
            },
        );
        let record = repobox_runtime_hosted::record::HostedRecord::reservation_for(
            crate::PROVIDER,
            "rbx-never-created",
            uuid::Uuid::nil(),
            "x",
        );
        assert!(record.sandbox_id.is_none());
        let error = runtime
            .stream_log_source(
                &record,
                "supervisor",
                10,
                false,
                Box::pin(std::future::pending()),
                &mut |_, _| Ok(()),
            )
            .await
            .expect_err("a reservation has no log surface");
        assert_eq!(error.code, StackErrorCode::HostedLogUnavailable.code());
        assert!(error.message.contains("names no sandbox"), "{error:?}");
    }
}
