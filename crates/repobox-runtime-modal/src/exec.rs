//! Hosted `stack exec`: run an argv vector inside the recorded sandbox.
//!
//! ADR 0001 §11: the sidecar's `exec` verb is `sandbox.exec(*argv)` then
//! `proc.wait()`, and the caller exits with that returncode — the same
//! contract Wave 1 gave the local `stack exec` path. This never touches
//! `app.rs` `run_stack_process`, and it never composes a host secret bundle:
//! the sandbox already holds the environment its launch injected, and the
//! audit's finding was precisely a `stack exec` that ran on the host with the
//! full preprod bundle.

use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};

use crate::ModalRuntime;
use crate::record::HostedRecord;
use crate::sidecar::{StreamSink, exec_remote_timeout_seconds, invoke_streaming};

/// Where the certified image mounts the workspace checkout (`image.py`:
/// `add_local_dir(repo_root, "/workspace/platform")`).
///
/// A hosted `stack exec` runs there for the same reason a local one runs in the
/// checkout: the argv an agent writes is relative to the repository, not to `/`.
pub const HOSTED_EXEC_WORKDIR: &str = "/workspace/platform";

/// A remote command that started and completed.
pub struct HostedExec {
    /// `argv[0]` only. The rest of the vector is caller text that can carry
    /// anything, so it never reaches an event — ADR 0001 §10 specifies
    /// `hosted_exec` data as `{argv_head, returncode}`.
    pub argv_head: String,
    /// The remote wait status, already normalized to `0..=255` by the sidecar
    /// (a signal death is reported as `128+signal`, matching the local path).
    pub returncode: u8,
}

impl ModalRuntime {
    /// Run `argv` inside `sandbox_id` and return its exit status.
    ///
    /// `argv` is passed as a **vector** the whole way down — into the JSON
    /// request, out of it in Python, and into `sandbox.exec(*argv)`. Nothing
    /// joins it into a shell string, so an argument containing `;` or `$(…)`
    /// stays one argument to one program instead of becoming syntax.
    ///
    /// `sink` receives each line of remote output, already redacted by
    /// [`crate::sidecar::redact_stream_line`], as it arrives.
    pub async fn exec_in_sandbox(
        &self,
        record: &HostedRecord,
        sandbox_id: &str,
        argv: &[String],
        sink: StreamSink<'_>,
    ) -> Result<HostedExec> {
        let Some(argv_head) = argv.first().filter(|head| !head.is_empty()) else {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "cli_usage_error",
                "`repobox stack exec` requires a command after `--`",
            )
            .with_suggestion("Run `repobox stack exec -- COMMAND [ARGS...]`."));
        };
        let request = serde_json::json!({
            "sandbox_id": sandbox_id,
            "sandbox_name": record.sandbox_name,
            "workspace_id": record.workspace_id,
            "environment": record.environment,
            "host_id": record.host_id,
            "argv": argv,
            "workdir": HOSTED_EXEC_WORKDIR,
            "exec_timeout_seconds": exec_remote_timeout_seconds(),
        });
        let response = invoke_streaming("exec", &request, sink).await?;
        Ok(HostedExec {
            argv_head: argv_head.clone(),
            returncode: exec_returncode(&response)?,
        })
    }
}

/// Read the remote exit status, or fail.
///
/// Fail-closed on purpose: a response without a usable `returncode` means the
/// command's outcome is unknown, and the one answer this must never produce is
/// the success the caller would read from a missing field defaulting to 0.
fn exec_returncode(response: &serde_json::Value) -> Result<u8> {
    let raw = response
        .get("returncode")
        .and_then(serde_json::Value::as_i64)
        .ok_or_else(|| {
            StackErrorCode::HostedSidecarFailed.exec_error(
                "the Modal sidecar finished `exec` without a returncode, so the command's exit status is unknown",
            )
        })?;
    u8::try_from(raw).map_err(|_| {
        StackErrorCode::HostedSidecarFailed.exec_error(format!(
            "the Modal sidecar reported an out-of-range exec returncode `{raw}`"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::exec_returncode;
    use repobox_core::stack_errors::StackErrorCode;

    #[test]
    fn a_response_without_a_returncode_is_a_failure_not_a_zero() {
        for response in [
            serde_json::json!({"ok": true, "verb": "exec"}),
            serde_json::json!({"ok": true, "verb": "exec", "returncode": null}),
            serde_json::json!({"ok": true, "verb": "exec", "returncode": "7"}),
        ] {
            let error = exec_returncode(&response).unwrap_err();
            assert_eq!(error.code, StackErrorCode::HostedSidecarFailed.code());
            // The suggestion is the field an agent acts on, and the catalog's
            // launch text would have it tear down the sandbox that is still up.
            let suggestion = error.suggestion.as_deref().expect("a suggestion");
            assert!(
                suggestion.contains("do not run `repobox stack down`"),
                "{suggestion}"
            );
            assert!(suggestion.contains("repobox stack exec"), "{suggestion}");
        }
    }

    #[test]
    fn out_of_range_returncodes_are_refused_rather_than_wrapped() {
        for raw in [-1, 256, 4096] {
            let error =
                exec_returncode(&serde_json::json!({"ok": true, "returncode": raw})).unwrap_err();
            assert_eq!(error.code, StackErrorCode::HostedSidecarFailed.code());
        }
        assert_eq!(
            exec_returncode(&serde_json::json!({"ok": true, "returncode": 7})).unwrap(),
            7
        );
        assert_eq!(
            exec_returncode(&serde_json::json!({"ok": true, "returncode": 0})).unwrap(),
            0
        );
        assert_eq!(
            exec_returncode(&serde_json::json!({"ok": true, "returncode": 255})).unwrap(),
            255
        );
    }
}
