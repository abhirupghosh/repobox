//! Hosted Modal `stack logs`: the Modal half of the log surface.
//!
//! The source table, the alias table and [`HostedLogOutcome`] are
//! provider-neutral and live in [`repobox_runtime_hosted::logs`]; what stays
//! here is the one verb that drives Modal's sidecar and its refusal wording.

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

use repobox_runtime_hosted::logs::{HostedLogOutcome, hosted_log_path};
use repobox_runtime_hosted::redact::redact_streamed_log_line;

/// The shared table this module's drift test pins `python/modal_sidecar.py` to.
#[cfg(test)]
use repobox_runtime_hosted::logs::{
    DEFAULT_HOSTED_LOG_SOURCE, HOSTED_LOG_DIR, HOSTED_LOG_SOURCES, resolve_hosted_log_source,
};

use crate::record::HostedRecord;
use crate::sidecar::{invoke_streaming, sidecar_deadline};

impl crate::ModalRuntime {
    /// Stream one hosted log source to `on_line`, already redacted.
    ///
    /// Redaction happens here rather than at the call site so no caller can
    /// forget it: every line the sandbox produced reaches `on_line` having gone
    /// through the same redactor as the sidecar's stderr tail.
    ///
    /// `follow` keeps the sidecar's stdin open as its cancel channel and drops
    /// the call deadline, because a follow is unbounded by construction. A
    /// bounded tail keeps the ordinary control-plane deadline.
    ///
    /// `interrupt` is how a follow ends. It is a parameter rather than "drop
    /// the future" because dropping would take the process-group kill path,
    /// which ADR 0001 §11 rules out as a follow cancel: closing the pipe is
    /// what cancels the *remote* exec.
    pub async fn stream_hosted_logs<F, C>(
        &self,
        record: &HostedRecord,
        source: &str,
        tail: usize,
        follow: bool,
        interrupt: C,
        mut on_line: F,
    ) -> Result<HostedLogOutcome>
    where
        F: FnMut(&str, &str) -> Result<()>,
        C: std::future::Future<Output = ()>,
    {
        let Some(sandbox_id) = record
            .sandbox_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Err(StackErrorCode::HostedLogUnavailable.error(
                "the hosted Modal record names no sandbox, so there is no log surface to read",
            ));
        };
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
        "reading `{}` in the hosted Modal sandbox exited {exit_code}; the certified supervisor creates each log only when it starts that service, so this usually means the sandbox never got that far",
        hosted_log_path(source),
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_HOSTED_LOG_SOURCE, HOSTED_LOG_SOURCES, HostedLogOutcome, hosted_log_path,
        resolve_hosted_log_source,
    };
    use repobox_core::stack_errors::StackErrorCode;

    #[test]
    fn no_binding_reads_the_supervisor_log() {
        assert_eq!(
            resolve_hosted_log_source(None).unwrap(),
            DEFAULT_HOSTED_LOG_SOURCE
        );
        assert_eq!(resolve_hosted_log_source(Some("  ")).unwrap(), "supervisor");
        assert_eq!(
            hosted_log_path("supervisor"),
            "/tmp/neura-logs/supervisor.log"
        );
    }

    #[test]
    fn manifest_binding_names_resolve_through_the_alias_table() {
        assert_eq!(resolve_hosted_log_source(Some("web")).unwrap(), "frontend");
        assert_eq!(resolve_hosted_log_source(Some("blob")).unwrap(), "minio");
        assert_eq!(
            resolve_hosted_log_source(Some("worker")).unwrap(),
            "temporal-worker"
        );
        assert_eq!(resolve_hosted_log_source(Some("api")).unwrap(), "api");
    }

    /// A name repobox cannot map is refused with the whole table, not guessed.
    #[test]
    fn an_unmappable_binding_is_refused_and_the_message_lists_every_source() {
        let error = resolve_hosted_log_source(Some("redis")).unwrap_err();
        assert_eq!(error.code, StackErrorCode::HostedLogSourceUnknown.code());
        assert_eq!(error.kind.exit_code(), 2);
        for (name, _) in HOSTED_LOG_SOURCES {
            assert!(
                error.message.contains(name),
                "the refusal must list `{name}`: {}",
                error.message
            );
        }
        assert!(error.message.contains("web -> frontend"));
    }

    /// The Rust table decides what `stack logs SOURCE` accepts; the Python
    /// table decides what path the sandbox actually reads. Drift between them
    /// is a source repobox accepts and the sidecar then refuses — or worse, a
    /// name that resolves to the wrong file.
    #[test]
    fn rust_and_python_log_source_tables_match() {
        let sidecar =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py");
        let output = std::process::Command::new("python3")
            .env(
                "PYTHONPATH",
                repobox_runtime_hosted::python::SHARED_PYTHON_DIR,
            )
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .args([
                "-c",
                "import importlib.util, json, sys; \
spec = importlib.util.spec_from_file_location('modal_sidecar', sys.argv[1]); \
module = importlib.util.module_from_spec(spec); \
spec.loader.exec_module(module); \
print(json.dumps({'dir': module.LOG_DIR, 'sources': module.LOG_SOURCES}, \
separators=(',', ':'), sort_keys=True), end='')",
                sidecar.to_str().expect("utf-8 sidecar path"),
            ])
            .output()
            .expect("python3 can dump the sidecar log sources");
        assert!(
            output.status.success(),
            "sidecar log-source dump failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dumped: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("sidecar log-source json");
        let expected = serde_json::json!({
            "dir": super::HOSTED_LOG_DIR,
            "sources": HOSTED_LOG_SOURCES
                .iter()
                .map(|(name, file)| ((*name).to_owned(), serde_json::json!(file)))
                .collect::<serde_json::Map<_, _>>(),
        });
        assert_eq!(
            dumped, expected,
            "python/modal_sidecar.py drifted from the Rust log-source table"
        );
    }

    /// The library guard for a record that names no sandbox.
    ///
    /// Unreachable from the CLI — `hosted_record_for` filters on
    /// `hosted_record_proves_a_sandbox`, so `stack logs` on a reservation exits
    /// 3 `stack_not_running` before this is called. It is kept and tested
    /// because `stream_hosted_logs` is public API of this crate: the
    /// alternative to the guard is an `unwrap` on somebody else's record, and a
    /// refusal that nothing exercises is a refusal that rots.
    #[tokio::test]
    async fn a_record_that_names_no_sandbox_is_refused_before_any_sidecar_spawns() {
        let directory = tempfile::tempdir().expect("temp workspace");
        let workspace_id = uuid::Uuid::nil();
        let runtime = crate::ModalRuntime::for_workspace(
            directory.path().to_path_buf(),
            workspace_id,
            "feature/x",
            repobox_core::paths::RepoboxPaths {
                config_dir: directory.path().join("config"),
                state_dir: directory.path().join("state"),
                cache_dir: directory.path().join("cache"),
            },
            directory.path().join("frontend"),
        );
        let record = crate::HostedRecord::reservation_for(
            crate::PROVIDER,
            "rbx-never-created",
            workspace_id,
            "x",
        );
        assert!(record.sandbox_id.is_none());
        // No `REPOBOX_MODAL_SIDECAR` is set and `uv` is never reached: the
        // guard must return before anything is spawned.
        let error = runtime
            .stream_hosted_logs(
                &record,
                "supervisor",
                10,
                false,
                std::future::pending(),
                |_, _| Ok(()),
            )
            .await
            .expect_err("a reservation has no log surface");
        assert_eq!(error.code, StackErrorCode::HostedLogUnavailable.code());
        assert_eq!(error.kind.exit_code(), 1);
        assert!(error.message.contains("names no sandbox"), "{error:?}");
    }

    /// Honest EOF, and its one carve-out.
    #[test]
    fn only_an_uninterrupted_read_turns_a_remote_exit_into_a_failure() {
        let clean = HostedLogOutcome {
            lines: 4,
            stream_errors: 0,
            exit_code: Some(0),
            eof_reported: true,
            interrupted: false,
        };
        assert_eq!(clean.reason(), "remote_exit");
        assert_eq!(clean.failing_exit_code(), None);

        let missing = HostedLogOutcome {
            exit_code: Some(1),
            ..clean
        };
        assert_eq!(missing.failing_exit_code(), Some(1));

        // Cancelling a remote `tail -F` leaves a signal-shaped code. Reported,
        // never fatal.
        let interrupted = HostedLogOutcome {
            exit_code: Some(143),
            interrupted: true,
            ..clean
        };
        assert_eq!(interrupted.reason(), "interrupted");
        assert_eq!(interrupted.failing_exit_code(), None);

        // A stream that stopped without an observed exit is not a clean finish
        // and is not a failure either; it says so and reports `null`.
        let truncated = HostedLogOutcome {
            exit_code: None,
            eof_reported: false,
            ..clean
        };
        assert_eq!(truncated.reason(), "stream_ended");
        assert_eq!(truncated.failing_exit_code(), None);
    }

    #[test]
    fn source_names_are_sorted_and_unique_and_map_to_distinct_files() {
        let names = HOSTED_LOG_SOURCES
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted, "the source table must be sorted and unique");
        let mut files = HOSTED_LOG_SOURCES
            .iter()
            .map(|(_, file)| *file)
            .collect::<Vec<_>>();
        files.sort_unstable();
        files.dedup();
        assert_eq!(files.len(), HOSTED_LOG_SOURCES.len());
    }
}
