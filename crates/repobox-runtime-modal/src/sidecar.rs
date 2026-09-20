//! Modal's sidecar: the [`SidecarSpec`] that aims the shared transport at
//! `python/modal_sidecar.py`, and thin wrappers so the rest of this crate keeps
//! calling `invoke(verb, …)` rather than threading the spec by hand.
//!
//! The transport itself — process group, deadlines, line caps, JSONL framing,
//! the stdin-EOF cancel — and the redactor live in `repobox-runtime-hosted`.

use std::path::Path;
use std::time::Duration;

use repobox_core::Result;
use repobox_runtime_hosted::sidecar::{self, SidecarSpec};

pub use repobox_runtime_hosted::redact::redact_streamed_log_line;
pub use repobox_runtime_hosted::sidecar::{StreamOutcome, StreamSink};

const SIDECAR_PATH_ENV: &str = "REPOBOX_MODAL_SIDECAR";
const EMBEDDED_SIDECAR: &str = include_str!("../python/modal_sidecar.py");
const EMBEDDED_IMAGE: &str = include_str!("../python/image.py");
const EMBEDDED_EXTRAS: &[(&str, &str)] = &[
    ("image.py", EMBEDDED_IMAGE),
    (
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[0].0,
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[0].1,
    ),
    (
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[1].0,
        repobox_runtime_hosted::python::SHARED_PYTHON_FILES[1].1,
    ),
];
pub const TTL_SECONDS: u64 = 21_600;
pub const IDLE_TIMEOUT_SECONDS: u64 = 7_200;

/// Operator override for the sidecar deadline, in whole seconds. A non-numeric
/// or zero value falls back to the per-verb default rather than disabling it.
const SIDECAR_TIMEOUT_ENV: &str = "REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS";
/// Operator override for the *remote* command's budget, in whole seconds.
/// Falls back to [`SIDECAR_TIMEOUT_ENV`] so an existing setting keeps working.
const EXEC_TIMEOUT_ENV: &str = "REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS";

/// Everything the shared transport needs in order to be Modal's.
pub(crate) const MODAL_SIDECAR: SidecarSpec = SidecarSpec {
    label: "Modal",
    path_env: SIDECAR_PATH_ENV,
    timeout_env: SIDECAR_TIMEOUT_ENV,
    exec_timeout_env: EXEC_TIMEOUT_ENV,
    package: "modal",
    python_version: "3.12",
    script_file_name: "modal_sidecar.py",
    script_stem: "modal_sidecar",
    source_python_dir: concat!(env!("CARGO_MANIFEST_DIR"), "/python"),
    cache_dir_name: "modal-sidecar",
    embedded_script: EMBEDDED_SIDECAR,
    // `image.py` is Modal's own; `allowlist.py` and `ignore.py` are the shared
    // modules both it and the sidecar import. They are written beside the
    // materialized script so a packaged install — where
    // `repobox-runtime-hosted/python` does not exist to be put on PYTHONPATH —
    // resolves the same modules rather than an inline copy. There is no inline
    // copy left to resolve.
    embedded_extras: EMBEDDED_EXTRAS,
};

pub async fn invoke(verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
    sidecar::invoke(&MODAL_SIDECAR, verb, request).await
}

/// [`invoke`] with an explicit deadline, for a caller that is cheaper than the
/// verb's default budget allows — see [`status_liveness_deadline`].
pub(crate) async fn invoke_within(
    verb: &str,
    request: &serde_json::Value,
    deadline: Duration,
) -> Result<serde_json::Value> {
    sidecar::invoke_within(&MODAL_SIDECAR, verb, request, deadline).await
}

pub async fn invoke_with_secret_file(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
) -> Result<serde_json::Value> {
    sidecar::invoke_with_secret_file(&MODAL_SIDECAR, verb, request, secret_file).await
}

pub(crate) async fn invoke_streaming<F, C>(
    verb: &str,
    request: &serde_json::Value,
    keep_stdin_open: bool,
    deadline: Option<Duration>,
    interrupt: C,
    on_event: F,
) -> Result<StreamOutcome>
where
    F: FnMut(&serde_json::Value) -> Result<()>,
    C: std::future::Future<Output = ()>,
{
    sidecar::invoke_streaming(
        &MODAL_SIDECAR,
        verb,
        request,
        keep_stdin_open,
        deadline,
        interrupt,
        on_event,
    )
    .await
}

/// The budget handed to the *remote* process for `exec`.
pub(crate) fn exec_remote_timeout_seconds() -> u64 {
    sidecar::exec_remote_timeout_seconds(&MODAL_SIDECAR)
}

/// How long the sidecar may run before the child is killed and the call fails.
pub(crate) fn sidecar_deadline(verb: &str) -> Duration {
    sidecar::sidecar_deadline(&MODAL_SIDECAR, verb)
}

/// The bound a read surface's liveness poll runs under.
pub(crate) fn status_liveness_deadline() -> Duration {
    sidecar::status_liveness_deadline(&MODAL_SIDECAR)
}

/// Test-only shims that keep the transport's spec out of the assertions below.
///
/// The tests are the ones that shipped with the Modal crate and they are left
/// byte-identical: what moved is where the code they exercise lives, not what
/// it does.
#[cfg(all(test, unix))]
use repobox_runtime_hosted::redact::{
    REDACTED_LINE, STDERR_TAIL_CHARS, STDERR_TAIL_LINE_CHARS, STDERR_TAIL_LINES,
    STREAM_LINE_MAX_CHARS, redact_secret_values, redact_sidecar_stderr,
};
#[cfg(all(test, unix))]
use repobox_runtime_hosted::sidecar::{
    CONTROL_TIMEOUT_SECONDS, CREATE_TIMEOUT_SECONDS, EXEC_DEADLINE_GRACE_SECONDS,
    EXEC_TIMEOUT_SECONDS, SIDECAR_LINE_BYTES, SIDECAR_STREAM_LINE_CHARS,
    STATUS_LIVENESS_TIMEOUT_SECONDS, read_capped_line,
};

#[cfg(all(test, unix))]
fn resolve_sidecar_script() -> Result<std::path::PathBuf> {
    sidecar::resolve_sidecar_script(&MODAL_SIDECAR)
}

#[cfg(all(test, unix))]
fn resolve_sidecar_script_from(
    candidates: &[std::path::PathBuf],
    cache_dir: &Path,
) -> Result<std::path::PathBuf> {
    sidecar::resolve_sidecar_script_from(&MODAL_SIDECAR, candidates, cache_dir)
}

#[cfg(all(test, unix))]
fn materialize_embedded_sidecar(directory: &Path) -> Result<std::path::PathBuf> {
    sidecar::materialize_embedded_sidecar(&MODAL_SIDECAR, directory)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        CONTROL_TIMEOUT_SECONDS, CREATE_TIMEOUT_SECONDS, EMBEDDED_IMAGE, EMBEDDED_SIDECAR,
        EXEC_DEADLINE_GRACE_SECONDS, EXEC_TIMEOUT_SECONDS, REDACTED_LINE, SIDECAR_LINE_BYTES,
        SIDECAR_STREAM_LINE_CHARS, STATUS_LIVENESS_TIMEOUT_SECONDS, STDERR_TAIL_CHARS,
        STDERR_TAIL_LINE_CHARS, STDERR_TAIL_LINES, STREAM_LINE_MAX_CHARS,
        materialize_embedded_sidecar, read_capped_line, redact_secret_values,
        redact_sidecar_stderr, redact_streamed_log_line, resolve_sidecar_script,
        resolve_sidecar_script_from, sidecar_deadline, status_liveness_deadline,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    #[test]
    fn source_tree_sidecar_is_preferred_when_present() {
        let script = resolve_sidecar_script().expect("resolve sidecar");
        assert_eq!(
            script,
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py")
        );
    }

    #[test]
    fn packaged_install_materializes_embedded_sidecar_when_search_paths_miss() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("does-not-exist.py");
        let cache = directory.path().join("cache");
        let path = resolve_sidecar_script_from(&[missing], &cache).expect("materialize sidecar");
        assert!(path.starts_with(&cache));
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents, EMBEDDED_SIDECAR);
        assert!(contents.contains("Sandbox.create"));
        assert!(contents.contains("encrypted_ports=[8080, 9000]"));
        let image = cache.join("image.py");
        assert_eq!(fs::read_to_string(&image).unwrap(), EMBEDDED_IMAGE);
        assert!(
            fs::read_to_string(&image)
                .unwrap()
                .contains("IGNORE_PATTERNS")
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let again = materialize_embedded_sidecar(&cache).expect("reuse materialized sidecar");
        assert_eq!(again, path);
    }

    #[test]
    fn stderr_tail_drops_lines_that_name_a_secret() {
        let tail = redact_sidecar_stderr(
            "Traceback (most recent call last):\n\
             modal.exception.RemoteError: image build failed at layer 7\n\
             secrets={'GITHUB_TOKEN': 'ghp-canary'}\n\
             DATABASE_URL=postgres://u:p@db.example/app\n\
             connecting to postgresql://user:secret@host:5432/db\n\
             https://admin:hunter2@gateway.example\n",
        );
        assert!(tail.contains("image build failed at layer 7"));
        assert!(!tail.contains("ghp-canary"));
        assert!(!tail.contains("GITHUB_TOKEN"));
        assert!(!tail.contains("hunter2"));
        assert!(!tail.contains("postgres://"));
        assert!(!tail.contains("postgresql://"));
        assert_eq!(tail.matches("[redacted: line named a secret]").count(), 4);
    }

    #[test]
    fn stderr_tail_is_bounded_and_keeps_the_last_lines() {
        let raw = (0..200)
            .map(|index| format!("line-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = redact_sidecar_stderr(&raw);
        assert!(tail.contains("line-199"));
        assert!(!tail.contains("line-100"));
        assert_eq!(tail.split(" | ").count(), STDERR_TAIL_LINES);
        assert_eq!(redact_sidecar_stderr("   \n\n"), "");
    }

    /// Realistic traceback lines are long enough that the character budget, not
    /// the line count, binds. The budget must be spent from the newest line
    /// backwards: a Python traceback puts the exception type and message last,
    /// which is the whole reason this tail exists.
    #[test]
    fn stderr_tail_spends_its_char_budget_on_the_newest_lines() {
        let raw = (0..STDERR_TAIL_LINES)
            .map(|index| format!("L{index:02} {}", "x".repeat(190)))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = redact_sidecar_stderr(&raw);
        assert!(tail.chars().count() <= STDERR_TAIL_CHARS);
        let newest = format!("L{:02}", STDERR_TAIL_LINES - 1);
        assert!(
            tail.contains(&newest),
            "the newest line must survive: {tail}"
        );
        assert!(
            !tail.contains("L00"),
            "the oldest line must be the one dropped: {tail}"
        );
        assert!(
            !tail.ends_with('…'),
            "the newest line must not be the truncated one: {tail}"
        );
    }

    /// One enormous newest line is capped per-line and still surfaced; the
    /// older line rides along because the per-line cap keeps it in budget.
    #[test]
    fn stderr_tail_caps_a_single_enormous_line_without_losing_it() {
        let raw = format!("older context line\n{}", "y".repeat(STDERR_TAIL_CHARS * 2));
        let tail = redact_sidecar_stderr(&raw);
        assert!(tail.chars().count() <= STDERR_TAIL_CHARS);
        assert!(tail.contains("older context line"));
        assert!(tail.ends_with('…'), "the capped line is the newest one");
        assert_eq!(
            tail.split(" | ").last().unwrap().chars().count(),
            STDERR_TAIL_LINE_CHARS + 1
        );
    }

    /// The sidecar's structured `error` field carries `str(exc)` for any
    /// uncaught exception and reaches an error envelope *and* the
    /// `hosted_sandbox_unreaped` JSONL event. A name list cannot see
    /// `AuthError: token ak-…`, so values are masked by shape too.
    #[test]
    fn secret_values_are_masked_where_a_line_cannot_be_dropped() {
        let masked = redact_secret_values(
            "terminate failed: AuthError: token as-supersecret-canary rejected; \
             MODAL_TOKEN_SECRET=as-another-canary invalid; \
             db postgresql://u:p4ssw0rd-canary@x/y; \
             fetch https://admin:hunter2@gateway.example/z failed; \
             ghp_averyrealgithubtokenvalue rejected",
        );
        for canary in [
            "supersecret-canary",
            "another-canary",
            "p4ssw0rd-canary",
            "hunter2",
            "averyrealgithubtokenvalue",
        ] {
            assert!(!masked.contains(canary), "{canary} survived: {masked}");
        }
        assert!(masked.contains("terminate failed: AuthError:"));
        assert!(masked.contains("[redacted: token]"));
        assert!(masked.contains("MODAL_TOKEN_SECRET=[redacted]"));
        assert!(masked.contains("[redacted: database url]"));
        assert!(masked.contains("[redacted: url with credentials]"));
    }

    /// Masking must not eat the diagnostic: ordinary Modal error text survives.
    #[test]
    fn value_masking_leaves_ordinary_diagnostics_intact() {
        let text = "modal.exception.RemoteError: image build failed at layer 7 for sandbox \
                    rbx-6f1c0a3e-2b7d-4f0a-9c11-2f9a7d4e5b60 at https://modal.com/logs/ap-123";
        assert_eq!(redact_secret_values(text), text);
    }

    /// Value masking also applies to stderr lines the name list lets through.
    #[test]
    fn stderr_tail_masks_token_shaped_values_on_surviving_lines() {
        let tail = redact_sidecar_stderr("AuthError: Token ak-liveliveliveliveliv is invalid\n");
        assert!(!tail.contains("ak-liveliveliveliveliv"), "{tail}");
        assert!(tail.contains("AuthError: Token [redacted: token] is invalid"));
    }

    /// Streamed sandbox log lines go through the *same* redactor as the stderr
    /// tail — both layers, same constants — rather than a second, weaker one
    /// written for logs. The supervisor log is the certified entrypoint's own
    /// stdout, so it is exactly where a weaker second implementation would leak.
    #[test]
    fn streamed_log_lines_use_the_same_two_layer_redactor_as_the_stderr_tail() {
        for (raw, expected) in [
            (
                "secrets={'GITHUB_TOKEN': 'ghp-canary'}",
                "[redacted: line named a secret]",
            ),
            (
                "psql postgresql://app:hunter2-canary@db/x",
                "[redacted: line named a secret]",
            ),
            (
                "AuthError: Token ak-liveliveliveliveliv is invalid",
                "AuthError: Token [redacted: token] is invalid",
            ),
            (
                "[supervisor] nginx bound :8080",
                "[supervisor] nginx bound :8080",
            ),
        ] {
            assert_eq!(redact_streamed_log_line(raw), expected);
            // The stderr tail reaches the same verdict for the same input, so
            // there is one policy rather than two that can drift.
            assert_eq!(redact_sidecar_stderr(raw), expected);
        }
    }

    /// The values the launcher itself mints, and the header shapes the
    /// certified image's own services print, must not reach an agent's stream.
    ///
    /// Every string here is a value repobox generates (`crate::supervisor`:
    /// `MINIO_ROOT_USER` is `rbx` + `random_token(8)`, `MINIO_ROOT_PASSWORD`
    /// and `DEV_LOGIN_SECRET` are `random_token(24)`) or a header the certified
    /// image emits into a log source repobox exposes — `minio.log`,
    /// `nginx.log`, `nginx-access.log`. Each one is a bare *value*: no
    /// allowlisted name stands next to it, so layer one cannot see it, and none
    /// carries a provider prefix, so the original layer two could not either.
    #[test]
    fn bare_launch_minted_credentials_never_reach_a_log_stream() {
        const MINTED_USER: &str = "rbx0a6d2cb923ea4b7f";
        const MINTED_PASS: &str = "9f2ac41be7d05a3388120e6b4fd7c19a55e3b8710d24cafe";
        for (raw, canary) in [
            (format!("RootUser: {MINTED_USER}"), MINTED_USER),
            (format!("RootPass: {MINTED_PASS}"), MINTED_PASS),
            (
                format!("mc alias set sandbox http://127.0.0.1:9000 {MINTED_USER} {MINTED_PASS}"),
                MINTED_PASS,
            ),
            (
                format!("[supervisor] dev login ready with secret {MINTED_PASS}"),
                MINTED_PASS,
            ),
            (
                "api request Authorization: Bearer CANARYBEARERTOKENVALUE".to_owned(),
                "CANARYBEARERTOKENVALUE",
            ),
            (
                "GET /api/x cookie=wos-session=CANARYSEALEDCOOKIEVALUE".to_owned(),
                "CANARYSEALEDCOOKIEVALUE",
            ),
            (
                "\"GET /b/o?X-Amz-Credential=CANARYAKID%2F20260831&X-Amz-Signature=canarysignature0123456789 HTTP/1.1\" 200".to_owned(),
                "canarysignature0123456789",
            ),
            (
                "issued token eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.CANARYSIGNATUREVALUE".to_owned(),
                "CANARYSIGNATUREVALUE",
            ),
        ] {
            let redacted = redact_streamed_log_line(&raw);
            assert!(
                !redacted.contains(canary),
                "`{canary}` survived redaction: {redacted}"
            );
            // The stderr tail reaches the same verdict, so there is one policy.
            assert!(!redact_sidecar_stderr(&raw).contains(canary), "{raw}");
        }
        // The access-log line keeps the request it describes; only the two
        // credential parameters are masked.
        let access = redact_streamed_log_line(
            "\"GET /b/o?X-Amz-Credential=CANARYAKID&X-Amz-Expires=900&X-Amz-Signature=canarysignature0123456789 HTTP/1.1\" 200",
        );
        assert!(access.contains("X-Amz-Expires=900"), "{access}");
        assert!(access.contains("X-Amz-Signature=[redacted]"), "{access}");
        assert!(access.ends_with("HTTP/1.1\" 200"), "{access}");
    }

    /// The certified supervisor's own diagnostics survive.
    ///
    /// Every line is a real `echo` from
    /// `scripts/modal_neura_start.sh` (line numbers in the 2026-08 certified
    /// copy: 80, 83-89, 143, 215, 659, 1312). All of them *name* an allowlisted
    /// secret or `DATABASE_URL`; none of them carries a value. Dropping them
    /// deletes exactly the output `hosted_sandbox_exited` and
    /// `hosted_not_ready_timeout` send an agent to `stack logs` to read.
    #[test]
    fn the_supervisors_own_fatal_and_warning_lines_survive_redaction() {
        for line in [
            "[supervisor] FATAL: NEURA_MODAL_DB=xata requires DATABASE_URL from the launcher",
            "[supervisor] WARNING no HARNESS_REPO_TOKEN/GITHUB_TOKEN - private git deps will fail",
            "[supervisor] npm registry auth: NPM_TOKEN present for /workspace/.npmrc",
            "[supervisor] db=xata - using injected DATABASE_URL (no in-sandbox postgres)",
            "[supervisor] FATAL: /workspace/.npmrc authenticates to GitHub Packages with ${NPM_TOKEN},",
            "[supervisor]   and NPM_TOKEN is unset - bun would send that literal string as the",
            "[supervisor]   so HARNESS_REPO_TOKEN/GITHUB_TOKEN are not substitutes. The launcher",
            "[supervisor] seed: skipping local postgres - DATABASE_URL is remote",
            "[supervisor] minio ready after 7s",
        ] {
            assert_eq!(
                redact_streamed_log_line(line),
                line,
                "the supervisor's own diagnostic was altered"
            );
        }
        // The one line that does carry a value keeps its message; only the
        // value is masked, and the line is not deleted.
        assert_eq!(
            redact_streamed_log_line(
                "[supervisor] starting frontend (next start, PEPPER_API_URL=http://127.0.0.1:8000)"
            ),
            "[supervisor] starting frontend (next start, PEPPER_API_URL=[redacted])"
        );
    }

    /// Layer one still fires the moment a credential name stands next to a
    /// value, in every quoting a log line puts around it.
    #[test]
    fn a_credential_name_next_to_a_value_still_drops_the_whole_line() {
        for line in [
            "env GITHUB_TOKEN=ghp-canaryvalue",
            "secrets={'WORKOS_API_KEY': 'canaryvalue'}",
            "{\"NPM_TOKEN\":\"canaryvalue\"}",
            "DATABASE_URL = redacted-by-someone-else",
            "MINIO_ROOT_PASSWORD: canaryvalue",
            // A denied name is dropped on a bare mention: the host's own
            // control-plane credentials have no business being logged at all.
            "modal.exception.AuthError: MODAL_TOKEN_ID is invalid",
        ] {
            assert_eq!(redact_streamed_log_line(line), REDACTED_LINE, "{line}");
        }
    }

    /// Whitespace is a fact about the line, not noise: a traceback frame's
    /// indentation and an access log's column alignment both survive.
    #[test]
    fn redaction_preserves_the_lines_own_whitespace() {
        let frame = "    File \"/workspace/app.py\", line 3, in main";
        assert_eq!(redact_streamed_log_line(frame), frame);
        let aligned = "2026-08-31 10:00:00   INFO    started\tin 3s";
        assert_eq!(redact_streamed_log_line(aligned), aligned);
    }

    /// A runaway line is capped rather than passed through, and the cap is far
    /// wider than the stderr tail's: a real traceback frame must survive.
    ///
    /// One cap for a log line and for a command's own output line, because one
    /// function bounds both.
    #[test]
    fn a_runaway_streamed_line_is_capped_at_the_stream_limit_not_the_stderr_limit() {
        let long = "x".repeat(STREAM_LINE_MAX_CHARS * 2);
        let capped = redact_streamed_log_line(&long);
        assert_eq!(capped.chars().count(), STREAM_LINE_MAX_CHARS + 1);
        assert!(capped.ends_with('…'));
        let frame = format!(
            "  File \"/workspace/app.py\", line 41, in {}",
            "n".repeat(300)
        );
        assert!(
            redact_streamed_log_line(&frame).contains(&"n".repeat(300)),
            "a 300-char frame must not be truncated the way a stderr tail line is"
        );
    }

    /// The env-var override is covered end-to-end by the CLI hung-sidecar test;
    /// mutating the process environment from a unit test is not thread-safe.
    #[test]
    fn create_gets_the_cold_bake_budget_and_control_verbs_do_not() {
        assert_eq!(
            sidecar_deadline("create").as_secs(),
            CREATE_TIMEOUT_SECONDS,
            "a cold image bake needs the ADR's generous budget"
        );
        assert_eq!(
            sidecar_deadline("exec").as_secs(),
            EXEC_TIMEOUT_SECONDS + EXEC_DEADLINE_GRACE_SECONDS,
            "the host outlives the remote deadline by the grace window, so a hung \
             command produces a structured failure instead of a bare SIGKILL"
        );
        assert_eq!(
            sidecar_deadline("terminate").as_secs(),
            CONTROL_TIMEOUT_SECONDS
        );
        assert_eq!(
            sidecar_deadline("reserve").as_secs(),
            CONTROL_TIMEOUT_SECONDS
        );
    }

    /// A read surface's poll is bounded far under the launch-path deadline.
    ///
    /// `stack status` cost one HTTP probe and a 10s request timeout before
    /// liveness existed. Under the control deadline a hung control plane — or
    /// a cold `uv` cache resolving `--with modal` — could hold it for five
    /// minutes, which is not a read surface any more.
    #[test]
    fn a_read_surfaces_liveness_poll_is_bounded_far_under_the_control_deadline() {
        assert_eq!(
            status_liveness_deadline().as_secs(),
            STATUS_LIVENESS_TIMEOUT_SECONDS
        );
        assert!(
            status_liveness_deadline() < sidecar_deadline("poll"),
            "a read surface must not inherit the launch-path budget"
        );
    }

    #[test]
    fn concurrent_materialize_does_not_share_a_temp_path() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        let workers = (0..8)
            .map(|_| {
                let cache = cache.clone();
                std::thread::spawn(move || materialize_embedded_sidecar(&cache))
            })
            .collect::<Vec<_>>();
        let mut paths = Vec::new();
        for worker in workers {
            paths.push(worker.join().expect("thread").expect("materialize sidecar"));
        }
        let first = &paths[0];
        for path in &paths {
            assert_eq!(path, first);
            assert_eq!(fs::read_to_string(path).unwrap(), EMBEDDED_SIDECAR);
        }
        let leftovers = fs::read_dir(&cache)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    /// A stand-in `modal` module whose behaviour is chosen by environment, so
    /// the real `terminate` verb can be driven without a Modal account.
    const FAKE_MODAL: &str = r#"import os


class _Sandbox:
    def __init__(self, object_id, name=None):
        self.object_id = object_id
        self.name = name

    def terminate(self):
        raised = os.environ.get("STUB_TERMINATE_RAISES", "")
        if raised:
            raise RuntimeError(raised)


class Sandbox:
    @staticmethod
    def from_id(object_id):
        return _Sandbox(object_id)

    @staticmethod
    def list():
        listed = os.environ.get("STUB_LIST", "")
        if listed == "!raise":
            raise RuntimeError("list is unavailable")
        return [_Sandbox(row.split("=")[1], row.split("=")[0]) for row in listed.split(",") if row]

    @staticmethod
    def from_name(app, name):
        resolved = os.environ.get("STUB_FROM_NAME", "")
        if resolved == "!raise-auth":
            # An error that is not absence: the question could not be asked.
            raise RuntimeError("AuthError: token expired")
        if not resolved:
            raise RuntimeError("sandbox not found")
        return _Sandbox(resolved, name)
"#;

    /// The real `python/modal_sidecar.py` `terminate` verb, against a fake SDK.
    ///
    /// Everything else that exercises this verb uses a shell stub that
    /// hand-writes the response, so nothing else proves the script the launcher
    /// actually ships answers the same way. The reap's `already_gone`, its
    /// recovery ladder, and its "the sidecar ran and Modal answered" failure
    /// shape are all read straight off these lines.
    #[test]
    fn the_python_terminate_verb_reports_already_gone_and_the_recovery_ladder() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("modal.py"), FAKE_MODAL).unwrap();
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py");

        for (label, request, environment, expected) in [
            (
                "a proven id that terminated",
                r#"{"sandbox_id":"sb-1"}"#,
                vec![],
                serde_json::json!({"ok": true, "verb": "terminate", "sandbox_id": "sb-1", "already_gone": false}),
            ),
            (
                "a proven id with nothing behind it",
                r#"{"sandbox_id":"sb-2"}"#,
                vec![("STUB_TERMINATE_RAISES", "Sandbox sb-2 not found")],
                serde_json::json!({"ok": true, "verb": "terminate", "sandbox_id": "sb-2", "already_gone": true}),
            ),
            (
                "a reservation the listing ladder resolves by name",
                r#"{"sandbox_name":"rbx-x"}"#,
                vec![("STUB_LIST", "rbx-x=sb-listed")],
                serde_json::json!({"ok": true, "verb": "terminate", "sandbox_id": "sb-listed", "already_gone": false}),
            ),
            (
                "a reservation only from_name resolves",
                r#"{"sandbox_name":"rbx-y"}"#,
                vec![("STUB_LIST", "!raise"), ("STUB_FROM_NAME", "sb-by-name")],
                serde_json::json!({"ok": true, "verb": "terminate", "sandbox_id": "sb-by-name", "already_gone": false}),
            ),
        ] {
            let mut command = python3();
            command.arg(&script).arg("terminate");
            command.env(
                "PYTHONPATH",
                repobox_runtime_hosted::python::python_path_with_shared(directory.path()),
            );
            for (name, value) in environment {
                command.env(name, value);
            }
            let response = run_python_terminate(command, request);
            assert_eq!(response, expected, "{label}");
        }

        // The failure `kind` is what the TTL reap classifies on, and getting it
        // wrong in either direction is a real defect: reading an unreadable
        // inventory as `sandbox_absent` deletes the only handle to a sandbox
        // that may still be billing, while reading a genuine absence as
        // `sidecar_failed` wedges a checkout lock forever. So each shape pins
        // its kind, not just its message.
        for (label, request, environment, kind, needle) in [
            (
                "a terminate Modal refused",
                r#"{"sandbox_id":"sb-3"}"#,
                vec![("STUB_TERMINATE_RAISES", "AuthError: expired")],
                "sidecar_failed",
                "terminate failed",
            ),
            (
                // Both rungs ran: the listing was readable and did not hold the
                // name, and `from_name` agreed it is not there.
                "a ladder that proved the name absent",
                r#"{"sandbox_name":"rbx-z"}"#,
                vec![],
                "sandbox_absent",
                "in neither this account's sandbox list nor its name index",
            ),
            (
                // The inventory could not be read at all, so nothing about the
                // sandbox was observed.
                "a ladder whose listing was unreadable",
                r#"{"sandbox_name":"rbx-z"}"#,
                vec![("STUB_LIST", "!raise")],
                "sidecar_failed",
                "could not recover sandbox_id",
            ),
            (
                // The listing was readable, but the second rung errored for a
                // reason that is not absence.
                "a ladder whose name lookup errored",
                r#"{"sandbox_name":"rbx-z"}"#,
                vec![("STUB_FROM_NAME", "!raise-auth")],
                "sidecar_failed",
                "could not recover sandbox_id",
            ),
        ] {
            let mut command = python3();
            command.arg(&script).arg("terminate");
            command.env(
                "PYTHONPATH",
                repobox_runtime_hosted::python::python_path_with_shared(directory.path()),
            );
            for (name, value) in environment {
                command.env(name, value);
            }
            let response = run_python_terminate(command, request);
            assert_eq!(response["ok"], serde_json::Value::Bool(false), "{label}");
            assert_eq!(
                response["kind"], kind,
                "the reap classifies on this kind: {label}"
            );
            let message = response["error"].as_str().unwrap_or_default();
            assert!(message.contains(needle), "{label}: {message}");
        }
    }

    fn python3() -> std::process::Command {
        let mut command = std::process::Command::new("python3");
        command.env(
            "PYTHONPATH",
            repobox_runtime_hosted::python::SHARED_PYTHON_DIR,
        );
        command.env("PYTHONDONTWRITEBYTECODE", "1");
        command
    }

    /// Feed one request to the sidecar on stdin and read its last JSON line.
    fn run_python_terminate(
        mut command: std::process::Command,
        request: &str,
    ) -> serde_json::Value {
        use std::io::Write as _;
        use std::process::Stdio;

        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("python3 can run the sidecar");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(request.as_bytes())
            .expect("write request");
        let output = child.wait_with_output().expect("sidecar exits");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_else(|| panic!("no JSON on stdout for {request}"));
        serde_json::from_str(line).expect("sidecar response is JSON")
    }
    /// Remote output is what the caller asked for, so the stream redactor keeps
    /// the line's own whitespace — unlike the stderr tail, which is a one-line
    /// diagnostic embedded in an envelope.
    #[test]
    fn stream_lines_keep_their_layout_while_values_are_masked() {
        assert_eq!(
            redact_streamed_log_line("    FAILED  tests/test_api.py::test_login   - 1 error"),
            "    FAILED  tests/test_api.py::test_login   - 1 error"
        );
        assert_eq!(
            redact_streamed_log_line("\tAuthError: token ghp_averyrealgithubtokenvalue rejected"),
            "\tAuthError: token [redacted: token] rejected"
        );
        assert_eq!(redact_streamed_log_line(""), "");
        assert_eq!(redact_streamed_log_line("   "), "   ");
    }

    /// A line that stands a credential name next to a value is dropped whole,
    /// on a command's own output exactly as on a log line. `printenv NAME`
    /// prints a bare value the name list cannot see, so the two layers are not
    /// interchangeable and both have to be on this path.
    #[test]
    fn stream_lines_that_assign_a_secret_a_value_are_dropped_whole() {
        for line in [
            "GITHUB_TOKEN=ghp-canary-value",
            "connecting to postgresql://user:p4ssw0rd-canary@host:5432/db",
            "https://admin:hunter2@gateway.example/z",
            "SESSION_COOKIE_PASSWORD: canary-value",
        ] {
            assert_eq!(
                redact_streamed_log_line(line),
                REDACTED_LINE,
                "{line} was not dropped"
            );
        }
        // A *mention* is not an assignment. This is the same rule the supervisor
        // diagnostics rely on, and it is why a caller's own `grep DATABASE_URL`
        // still shows them which file matched.
        for line in ["DATABASE_URL is set", "SESSION_COOKIE_PASSWORD loaded"] {
            assert_eq!(redact_streamed_log_line(line), line, "{line} was dropped");
        }
    }

    /// One pathological line must not become unbounded memory in the caller.
    #[test]
    fn stream_lines_are_bounded() {
        let redacted = redact_streamed_log_line(&"z".repeat(STREAM_LINE_MAX_CHARS * 3));
        assert_eq!(redacted.chars().count(), STREAM_LINE_MAX_CHARS + 1);
        assert!(redacted.ends_with('…'));
    }

    /// The bound must not disable the drop-whole layer. Truncating before
    /// classifying meant a line whose value appeared early and whose secret
    /// *name* appeared past the bound kept the value and lost the name — the
    /// single-line config dump is exactly that shape.
    #[test]
    fn a_secret_name_past_the_bound_still_drops_the_whole_line() {
        let line = format!(
            "leakvalue-CANARY-abc123 {} GITHUB_TOKEN=ghp-canary",
            "x".repeat(STREAM_LINE_MAX_CHARS + 1_000)
        );
        assert_eq!(redact_streamed_log_line(&line), REDACTED_LINE);
        // The surviving-line path is still bounded.
        let harmless = format!("value {}", "x".repeat(STREAM_LINE_MAX_CHARS + 1_000));
        assert_eq!(
            redact_streamed_log_line(&harmless).chars().count(),
            STREAM_LINE_MAX_CHARS + 1
        );
    }

    /// A name list cannot see a bare value, and the value shapes that actually
    /// live in a hosted sandbox are wider than the Modal/GitHub/Slack set the
    /// stderr tail was written for. `WORKOS_API_KEY` is the first entry of the
    /// hosted allowlist, so `printenv WORKOS_API_KEY` prints an `sk_` value
    /// into the transcript; `NPM_TOKEN` prints an `npm_` one.
    /// Each shape is **assembled** from its provider prefix and a body that says
    /// out loud it is not a key, rather than written as one literal.
    ///
    /// A literal in the shape of a live provider key is the exact thing this
    /// repository's own `gitleaks` gate is built to find, and it scans history,
    /// so a fixture written the obvious way fails the gate on every commit
    /// forever after. The fix is not to allowlist the file — an allowlisted path
    /// is where a real leak hides later — but to stop putting a key-shaped
    /// literal in the tree at all. Nothing about the rule under test moves:
    /// [`redact_secret_token`] sees the assembled string, which is the same
    /// bytes a sandbox would have printed.
    #[test]
    fn provider_token_shapes_cover_the_keys_this_sandbox_actually_holds() {
        for (context, prefix, body) in [
            // `WORKOS_API_KEY` is the first entry of the hosted allowlist, so
            // `printenv WORKOS_API_KEY` prints this shape into a transcript.
            ("printenv says", "sk_", "test_EXAMPLE_workos_value_12345"),
            ("registry auth", "npm_", "EXAMPLEregistrytokennotreal0123"),
            ("aws id", "AKIA", "EXAMPLE7NOTAREALKEYID"),
            ("sts id", "ASIA", "EXAMPLE7NOTAREALKEYID"),
            ("stripe", "rk_", "live_EXAMPLErestrictedkeynotreal"),
            ("gitlab", "glpat-", "EXAMPLEgitlabtokennotreal01"),
        ] {
            let value = format!("{prefix}{body}");
            let line = format!("{context} {value} rejected");
            let redacted = redact_streamed_log_line(&line);
            assert!(!redacted.contains(body), "{body} survived: {redacted}");
            assert!(
                redacted.contains("[redacted: token]"),
                "{line} was not masked: {redacted}"
            );
        }
        // Ordinary uppercase prose must not be mistaken for an AWS key id.
        assert_eq!(redact_streamed_log_line("ASIA REGION"), "ASIA REGION");
    }

    /// `NAME=value` is the env-pair shape; `"name": "value"` is the shape the
    /// same output takes the moment a command prints JSON — a config dump, an
    /// API response, `jq`, a failing assertion diff. The whitespace tokenizer
    /// cannot see the second one, because the separator ends the token.
    #[test]
    fn json_and_yaml_name_value_pairs_are_masked_too() {
        // The structural punctuation around the value survives, so the line
        // still reads as the JSON the command printed.
        assert_eq!(
            redact_streamed_log_line(r#"  {"db": {"password": "EXAMPLE-NOT-A-SECRET"}}"#),
            r#"  {"db": {"password": "[redacted: credential]"}}"#
        );
        assert_eq!(
            redact_streamed_log_line(r#"{"api_key": "sekrit-canary", "host": "db.example"}"#),
            r#"{"api_key": "[redacted: credential]", "host": "db.example"}"#
        );
        // The value-side rule still applies to the tokens a name did not claim.
        assert_eq!(
            redact_streamed_log_line(r#"{"note": "fine", "count": 3}"#),
            r#"{"note": "fine", "count": 3}"#
        );
    }

    /// A JWT and a session cookie carry no provider prefix, so the value layer
    /// is blind to them and the header name is the only signal. `curl -v`, an
    /// HTTP debug log, and a failing request dump all print one.
    ///
    /// The whole line is *not* dropped for it. Both lanes wanted this covered
    /// and reached different answers; masking the value is the stronger one,
    /// because a dropped line takes the request that failed with it, and the
    /// credential is gone either way.
    #[test]
    fn credential_bearing_headers_mask_the_value_and_keep_the_line() {
        for (line, expected) in [
            (
                "> Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.canarypayloadvalue.sigcanary",
                "> Authorization: Bearer [redacted: credential]",
            ),
            (
                "  authorization: Basic Y2FuYXJ5OnNlY3JldA==",
                "  authorization: Basic [redacted: credential]",
            ),
            (
                "x-api-key: canary-api-key-value",
                "x-api-key: [redacted: credential]",
            ),
            (
                "x-auth-token: canary-opaque-session",
                "x-auth-token: [redacted: credential]",
            ),
            (
                "Proxy-Authorization: Bearer canary",
                "Proxy-Authorization: Bearer [redacted: credential]",
            ),
        ] {
            assert_eq!(redact_streamed_log_line(line), expected, "{line}");
        }
        // The word alone is not a header, and eating the word after it would
        // silently rewrite a caller's own test results — which is its own kind
        // of dishonesty, and the reason the introducer list is closed.
        for line in [
            "authorization failed for user",
            "tests/test_auth.py::test_authorization: PASSED",
            "  x-api-keyring: rotated",
        ] {
            assert_eq!(redact_streamed_log_line(line), line, "{line} was altered");
        }
    }

    /// One remote line must cost this process the cap, not the line. The
    /// emitted bound alone did not do that: the whole line was resident before
    /// anything truncated it, and `exec` is the one verb whose output is
    /// caller-controlled on an hour-long budget.
    #[tokio::test]
    async fn one_enormous_line_costs_the_cap_and_not_the_line() {
        let mut input = "x".repeat(4 * 1024 * 1024).into_bytes();
        input.push(b'\n');
        input.extend_from_slice(b"after\n");
        let mut reader = tokio::io::BufReader::new(input.as_slice());
        let mut line = Vec::new();

        assert_eq!(
            read_capped_line(&mut reader, 1_024, &mut line)
                .await
                .unwrap(),
            Some(true),
            "a cut line must report that it lost bytes"
        );
        assert_eq!(line.len(), 1_024, "the line was buffered past its cap");
        assert!(line.capacity() < 4 * 1024 * 1024);

        // The remainder was consumed, not left to corrupt the next line: the
        // structured response is read off this same stream.
        assert_eq!(
            read_capped_line(&mut reader, 1_024, &mut line)
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(line, b"after");
        assert_eq!(
            read_capped_line(&mut reader, 1_024, &mut line)
                .await
                .unwrap(),
            None
        );
    }

    /// Lines shorter than the cap survive whole, including a final line with no
    /// trailing newline (which is what a killed sidecar leaves behind).
    #[tokio::test]
    async fn capped_reads_preserve_ordinary_lines() {
        let mut reader = tokio::io::BufReader::new(&b"one\r\ntwo\n\nthree"[..]);
        let mut line = Vec::new();
        let mut seen = Vec::new();
        while let Some(truncated) = read_capped_line(&mut reader, SIDECAR_LINE_BYTES, &mut line)
            .await
            .unwrap()
        {
            assert!(!truncated);
            seen.push(
                String::from_utf8_lossy(&line)
                    .trim_end_matches('\r')
                    .to_owned(),
            );
        }
        assert_eq!(seen, ["one", "two", "", "three"]);
    }

    /// The sidecar's own per-line bound and this crate's must stay in step: the
    /// byte cap has to hold the JSON encoding of a line the sidecar will emit,
    /// even when every character escapes, or a legitimate line gets cut and
    /// stops parsing as JSON.
    #[test]
    fn the_two_line_bounds_agree_with_the_python_sidecar() {
        let declared = EMBEDDED_SIDECAR
            .lines()
            .find_map(|line| line.strip_prefix("STREAM_LINE_CHARS = "))
            .expect("the sidecar declares its per-line bound")
            .replace('_', "")
            .parse::<usize>()
            .expect("the sidecar's line bound is a number");
        assert_eq!(
            declared, SIDECAR_STREAM_LINE_CHARS,
            "the sidecar's line bound and this crate's view of it drifted"
        );
        // The two ordering invariants are compile-time assertions beside the
        // constants; this test is the cross-language half they cannot cover.
    }

    /// The deferral must not swallow a diagnostic: `AuthError:` names nothing.
    #[test]
    fn ordinary_colon_terminated_words_do_not_defer() {
        assert_eq!(
            redact_streamed_log_line("AuthError: token ghp_averyrealgithubtokenvalue rejected"),
            "AuthError: token [redacted: token] rejected"
        );
        assert_eq!(
            redact_streamed_log_line("FAILED: tests/test_api.py::test_login"),
            "FAILED: tests/test_api.py::test_login"
        );
    }

    /// The golden-dogfood gate's in-sandbox data lane reports the status and
    /// the source of a live read, and it reads those answers back out of this
    /// redactor's output. Any name carrying `SESSION` or `COOKIE` is dropped
    /// by [`name_is_secret_ish`], so a marker field named for either would
    /// come back `[redacted]` and the gate could not observe its own success.
    ///
    /// The lane used to sign in and report `signed_in_jar=…`; the dev-login
    /// route it used is gone (2026-09-20), and the surviving marker carries
    /// only `data` and `source`. The abandoned spellings are still asserted
    /// below, because they record why the field names are what they are.
    ///
    /// This test is here, in the crate that owns the rule, because the gate's
    /// own fixtures exercise the gate's mirror of these rules rather than this
    /// function. If a future rule swallows the marker, this fails rather than
    /// the next hosted run.
    #[test]
    fn the_golden_dogfood_data_marker_survives_redaction() {
        // The whole assertion line, as the gate's in-sandbox lane emits it: the
        // gate parses every field back out of this, so any one of them being
        // masked makes a sub-check unable to observe its own result.
        let line = "DATA data=200 source=pepper";
        assert_eq!(
            redact_streamed_log_line(line),
            line,
            "scripts/golden-dogfood.sh parses data and source out of this line"
        );
        // Each of these is a spelling that was tried and had to be abandoned.
        // `name_is_secret_ish` matches on a name *containing* the marker, so
        // the obvious words all lose: COOKIE and SESSION mask the value, and
        // DEV_LOGIN drops the entire line.
        for swallowed in [
            "DATA data=200 cookie=yes source=pepper",
            "DATA data=200 session_cookie_present=yes source=pepper",
            "DATA data=200 secret_header=sent source=pepper",
            "DATA data=200 dev_login_header=sent source=pepper",
        ] {
            assert_ne!(
                redact_streamed_log_line(swallowed),
                swallowed,
                "a name carrying COOKIE, SESSION, SECRET or DEV_LOGIN is expected to be redacted: {swallowed}"
            );
        }
    }
}
