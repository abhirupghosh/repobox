//! Hosted `stack logs`: the sandbox's log surface, read from the host.
//!
//! # Why `sandbox.exec tail`, not `Sandbox.stdout`
//!
//! ADR 0001 §11 chose `sandbox.exec tail -F /tmp/neura-logs/<file>` and §1
//! records why the directory exists: the certified `scripts/modal_neura_start.sh`
//! sets `LOG_DIR=/tmp/neura-logs`, tees its own stdout into
//! `supervisor.log`, and redirects every long-running child it starts into its
//! own file there (`api.log`, `frontend.log`, `nginx.log`, `minio.log`,
//! `postgres.log`, …).
//!
//! Modal's SDK does expose the sandbox's entrypoint stdout, and it was the
//! obvious alternative. It is the wrong surface for this verb on three counts,
//! all of them properties of the certified image rather than taste:
//!
//! 1. **Granularity.** Entrypoint stdout is exactly one stream — the
//!    supervisor's — because every other service is redirected into a file
//!    before it ever reaches fd 1. `stack logs api` could not be answered
//!    from it at all.
//! 2. **Bounded tail.** `--tail N` is a *tail*. A remote `tail -n N` reads the
//!    last N lines in the sandbox; the SDK stream would have to be read from
//!    the beginning and buffered on the host to find its end, which for a
//!    45-minute cold boot is the whole boot log to print 200 lines.
//! 3. **Stream separation and an exit code.** `exec` gives stdout, stderr and
//!    a returncode, so "that log does not exist yet" is a reportable fact
//!    (`hosted_log_unavailable`) instead of an empty, successful stream.
//!
//! The cost of the chosen design is honest and stated: it runs a process
//! *inside* the sandbox, so it needs the sandbox to be alive and to have `tail`
//! (the certified image is Debian-based, so it does).

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

use crate::record::HostedRecord;
use crate::sidecar::{invoke_streaming, redact_streamed_log_line, sidecar_deadline};

/// Where the certified supervisor writes. Kept equal to `LOG_DIR` in
/// `python/modal_sidecar.py`; drift fails a parity test.
pub const HOSTED_LOG_DIR: &str = "/tmp/neura-logs";

/// The source read when `stack logs` is given no binding: the supervisor's own
/// stdout, which is the only stream that exists before any service starts and
/// therefore the only useful answer for a sandbox that never came up.
pub const DEFAULT_HOSTED_LOG_SOURCE: &str = "supervisor";

/// Source name -> file under [`HOSTED_LOG_DIR`]. Sorted, and kept equal to
/// `LOG_SOURCES` in `python/modal_sidecar.py`.
///
/// Every file the certified `scripts/modal_neura_start.sh` writes under
/// `LOG_DIR`, not just the long-running services. The last five are the
/// one-shot database diagnostics — the RLS gate's before/after transcripts, the
/// per-tenant probes, and the restore log — and they are the surface that
/// explains a seed or RLS failure inside the sandbox, which is the class of
/// boot failure the host can see nothing else about. Refusing them would send
/// an agent to a log that cannot answer.
pub const HOSTED_LOG_SOURCES: [(&str, &str); 17] = [
    ("alembic", "alembic.log"),
    ("api", "api.log"),
    ("branch-baseline", "branch-baseline.log"),
    ("frontend", "frontend.log"),
    ("frontend-build", "frontend-build.log"),
    ("minio", "minio.log"),
    ("nginx", "nginx.log"),
    ("nginx-access", "nginx-access.log"),
    ("pg-restore", "pg-restore.log"),
    ("postgres", "postgres.log"),
    ("rls-gate-post", "rls-gate-post.log"),
    ("seed", "seed.log"),
    ("supervisor", "supervisor.log"),
    ("temporal", "temporal.log"),
    ("temporal-worker", "temporal-worker.log"),
    ("tenant-probe-baseline", "tenant-probe-baseline.log"),
    ("tenant-probe-post", "tenant-probe-post.log"),
];

/// Workspace binding names that name a source under a different word.
///
/// `stack logs web` is what an agent types after reading `stack status`, whose
/// rows are the manifest's binding names; the certified supervisor calls the
/// same thing `frontend`. Translating here keeps one vocabulary on the CLI.
const HOSTED_LOG_BINDING_ALIASES: [(&str, &str); 5] = [
    ("blob", "minio"),
    ("gateway", "nginx"),
    ("web", "frontend"),
    ("worker", "temporal-worker"),
    ("workflows", "temporal"),
];

/// Resolve a `stack logs [BINDING]` argument onto a hosted log source.
///
/// A name that is neither a source nor an alias is refused rather than guessed
/// at: `stack logs postgres` and `stack logs redis` are both plausible things
/// to type, and only one of them has a log inside the sandbox. The refusal
/// lists every source, because the alternative is an agent bisecting the table
/// one invocation at a time.
pub fn resolve_hosted_log_source(binding: Option<&str>) -> Result<&'static str> {
    let Some(binding) = binding.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(DEFAULT_HOSTED_LOG_SOURCE);
    };
    if let Some((name, _)) = HOSTED_LOG_SOURCES.iter().find(|(name, _)| *name == binding) {
        return Ok(name);
    }
    if let Some((_, source)) = HOSTED_LOG_BINDING_ALIASES
        .iter()
        .find(|(alias, _)| *alias == binding)
    {
        return Ok(source);
    }
    Err(StackErrorCode::HostedLogSourceUnknown.error(format!(
        "`{binding}` is not a hosted Modal log source; the sandbox's `{HOSTED_LOG_DIR}` holds {}",
        hosted_log_source_list()
    )))
}

/// The in-sandbox path a source reads, for the `hosted_log_source` event.
pub fn hosted_log_path(source: &str) -> String {
    let file = HOSTED_LOG_SOURCES
        .iter()
        .find(|(name, _)| *name == source)
        .map_or("supervisor.log", |(_, file)| *file);
    format!("{HOSTED_LOG_DIR}/{file}")
}

fn hosted_log_source_list() -> String {
    let sources = HOSTED_LOG_SOURCES
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    let aliases = HOSTED_LOG_BINDING_ALIASES
        .iter()
        .map(|(alias, source)| format!("{alias} -> {source}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{sources} (binding aliases: {aliases})")
}

/// What a hosted log read produced. `exit_code` is the **remote** `tail`'s,
/// which is how "that log does not exist yet" becomes a reportable fact.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostedLogOutcome {
    /// Lines the sandbox produced. A stream that broke mid-read contributes a
    /// marker to the output but **not** to this count: `lines` is what the log
    /// held, and conflating it with a transport failure would report `N + 1`
    /// for a read that lost the last line rather than gained one.
    pub lines: u64,
    /// Markers the in-sandbox reader emitted because one of its streams broke.
    /// Non-zero means the read is incomplete, whatever `exit_code` says.
    pub stream_errors: u64,
    pub exit_code: Option<i64>,
    /// Whether the sidecar reported a terminal `eof` at all. `false` means the
    /// stream ended without one, and `exit_code` is then unknown rather than
    /// zero — the caller must not report a clean finish it never saw.
    pub eof_reported: bool,
    /// Whether the operator ended the follow.
    pub interrupted: bool,
}

impl HostedLogOutcome {
    /// Why the stream ended, in one wire word.
    ///
    /// `interrupted` outranks the others: a follow the operator stopped did not
    /// reach any remote exit, and reporting `stream_ended` for it would read as
    /// a sandbox that went away.
    pub const fn reason(&self) -> &'static str {
        if self.interrupted {
            "interrupted"
        } else if self.eof_reported {
            "remote_exit"
        } else {
            "stream_ended"
        }
    }

    /// The remote exit that should fail the command, if any.
    ///
    /// A follow the operator ended is a success however the in-sandbox reader
    /// was torn down: cancelling `tail -F` leaves a signal-shaped exit code,
    /// and failing on it would make every interrupt look like a broken sandbox.
    /// A read that was *not* interrupted reports any non-zero exit, because
    /// that is how "the supervisor never created this log" surfaces instead of
    /// an empty, successful stream.
    pub const fn failing_exit_code(&self) -> Option<i64> {
        match self.exit_code {
            Some(code) if code != 0 && !self.interrupted => Some(code),
            _ => None,
        }
    }
}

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
        );
        let record = crate::HostedRecord::reservation("rbx-never-created", workspace_id, "x");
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
