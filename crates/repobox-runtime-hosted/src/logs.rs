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
