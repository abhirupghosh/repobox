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
use crate::sidecar::{
    StreamSink, exec_remote_timeout_seconds, invoke_streaming, redact_streamed_log_line,
    sidecar_deadline,
};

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
    /// [`crate::sidecar::redact_streamed_log_line`], as it arrives — the same
    /// redactor and the same per-line bound hosted `stack logs` uses.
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
        // The one `result` event, kept rather than acted on line by line: every
        // check below has to see the whole thing, and a missing one is a
        // failure rather than a default.
        let mut result = None;
        invoke_streaming(
            "exec",
            &request,
            // Nothing cancels a hosted exec through the pipe: the remote
            // command carries its own budget, and this host's interrupt is
            // handled by the caller. Stdin closes as soon as the request is
            // written, which is what the sidecar's `exec` verb reads to EOF.
            false,
            Some(sidecar_deadline("exec")),
            std::future::pending(),
            |event| {
                match event.get("event").and_then(serde_json::Value::as_str) {
                    Some("line") => {
                        let stream = event
                            .get("stream")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("stdout");
                        let raw = event
                            .get("line")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        // Redacted in this crate, not at the call site: a
                        // caller that forgot would publish raw sandbox output.
                        sink(stream, &redact_streamed_log_line(raw));
                    }
                    Some("result") => result = Some(event.clone()),
                    _ => {}
                }
                Ok(())
            },
        )
        .await?;
        let Some(response) = result else {
            return Err(StackErrorCode::HostedSidecarFailed.exec_error(
                "the Modal sidecar streamed `exec` without a final result, so the command's exit status is unknown",
            ));
        };
        exec_ran_in_the_requested_workdir(&response, HOSTED_EXEC_WORKDIR)?;
        exec_output_was_complete(&response)?;
        Ok(HostedExec {
            argv_head: argv_head.clone(),
            returncode: exec_returncode(&response)?,
        })
    }
}

/// Refuse a response whose command did not run where it was asked to.
///
/// The `--dry-run` receipt prints `workdir` and the agent contract pins
/// `/workspace/platform`, and an argv an agent writes is relative to the
/// checkout: `rm -rf build` means something different one directory up. The
/// sidecar therefore echoes the directory it used, and a mismatch — or a
/// sidecar that will not say — is a failure rather than a silent relocation.
fn exec_ran_in_the_requested_workdir(response: &serde_json::Value, requested: &str) -> Result<()> {
    match response.get("workdir").and_then(serde_json::Value::as_str) {
        Some(workdir) if workdir == requested => Ok(()),
        Some(workdir) => Err(StackErrorCode::HostedSidecarFailed.exec_error(format!(
            "the Modal sidecar ran the command in `{workdir}` instead of `{requested}`"
        ))),
        None => Err(StackErrorCode::HostedSidecarFailed.exec_error(format!(
            "the Modal sidecar did not report the directory it ran the command in, so `{requested}` is unproven"
        ))),
    }
}

/// Refuse a response that lost part of the command's output.
///
/// The sidecar sets `output_truncated` when a remote stream ended in an error
/// rather than at end of file, which at the caller is indistinguishable from a
/// command that printed nothing. Output is half of what `exec` returns, so an
/// unknown there fails closed on the same terms an unknown `returncode` does.
fn exec_output_was_complete(response: &serde_json::Value) -> Result<()> {
    if response
        .get("output_truncated")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Err(StackErrorCode::HostedSidecarFailed.exec_error(
            "the Modal sidecar lost part of the command's output: a remote stream ended in an error rather than at end of file, so what the command printed is unknown",
        ));
    }
    Ok(())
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
    use super::{
        HOSTED_EXEC_WORKDIR, exec_output_was_complete, exec_ran_in_the_requested_workdir,
        exec_returncode,
    };
    use repobox_core::stack_errors::StackErrorCode;

    /// A command that ran somewhere other than the checkout did not do what
    /// the caller asked, and the receipt would still have said it did.
    #[test]
    fn a_command_that_ran_elsewhere_is_a_failure_not_a_relocation() {
        for response in [
            serde_json::json!({"ok": true, "returncode": 0}),
            serde_json::json!({"ok": true, "returncode": 0, "workdir": null}),
            serde_json::json!({"ok": true, "returncode": 0, "workdir": "/"}),
            serde_json::json!({"ok": true, "returncode": 0, "workdir": "/workspace"}),
        ] {
            let error = exec_ran_in_the_requested_workdir(&response, HOSTED_EXEC_WORKDIR)
                .expect_err("an unproven workdir must fail");
            assert_eq!(error.code, StackErrorCode::HostedSidecarFailed.code());
        }
        assert!(
            exec_ran_in_the_requested_workdir(
                &serde_json::json!({"ok": true, "workdir": HOSTED_EXEC_WORKDIR}),
                HOSTED_EXEC_WORKDIR,
            )
            .is_ok()
        );
    }

    /// Losing every line of a command's output looks exactly like a command
    /// that printed nothing, so the sidecar says which it was.
    #[test]
    fn lost_output_is_a_failure_not_a_silent_zero() {
        let error = exec_output_was_complete(
            &serde_json::json!({"ok": true, "returncode": 0, "output_truncated": true}),
        )
        .expect_err("lost output must fail");
        assert_eq!(error.code, StackErrorCode::HostedSidecarFailed.code());
        for response in [
            serde_json::json!({"ok": true, "returncode": 0}),
            serde_json::json!({"ok": true, "returncode": 0, "output_truncated": false}),
        ] {
            assert!(exec_output_was_complete(&response).is_ok());
        }
    }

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
