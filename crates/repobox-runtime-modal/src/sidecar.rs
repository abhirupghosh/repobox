use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::allowlist::{SECRET_ALLOWLIST, SECRET_FILE_ENV};

const SIDECAR_PATH_ENV: &str = "REPOBOX_MODAL_SIDECAR";
const EMBEDDED_SIDECAR: &str = include_str!("../python/modal_sidecar.py");
const EMBEDDED_IMAGE: &str = include_str!("../python/image.py");
pub const TTL_SECONDS: u64 = 21_600;
pub const IDLE_TIMEOUT_SECONDS: u64 = 7_200;

/// Operator override for the sidecar deadline, in whole seconds. A non-numeric
/// or zero value falls back to the per-verb default rather than disabling it.
const SIDECAR_TIMEOUT_ENV: &str = "REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS";
/// ADR 0001 §5 budgets 45 minutes for a cold image bake plus tunnel allocation.
const CREATE_TIMEOUT_SECONDS: u64 = 2_700;
/// `reserve` and `terminate` are control-plane calls; they never bake an image.
const CONTROL_TIMEOUT_SECONDS: u64 = 300;
/// Bounds on the sidecar stderr tail surfaced in an error envelope.
const STDERR_TAIL_LINES: usize = 12;
const STDERR_TAIL_LINE_CHARS: usize = 200;
const STDERR_TAIL_CHARS: usize = 1_200;

pub async fn invoke(verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
    invoke_with_secret_file(verb, request, None).await
}

pub async fn invoke_with_secret_file(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
) -> Result<serde_json::Value> {
    let payload = serde_json::to_vec(request).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_sidecar_encode_failed",
            error.to_string(),
        )
    })?;
    let mut command = sidecar_command(verb)?;
    if let Some(path) = secret_file {
        command.env(SECRET_FILE_ENV, path);
    }
    command
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let result = run_sidecar(verb, command, &payload).await;
    if let Some(path) = secret_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// How long the sidecar may run before the child is killed and the call fails.
fn sidecar_deadline(verb: &str) -> Duration {
    let default = if verb == "create" {
        CREATE_TIMEOUT_SECONDS
    } else {
        CONTROL_TIMEOUT_SECONDS
    };
    let seconds = std::env::var(SIDECAR_TIMEOUT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(default);
    Duration::from_secs(seconds)
}

/// A bounded, secret-redacted tail of the sidecar's stderr.
///
/// Redaction is name-list filtering: any line that names an allowlisted secret,
/// the secret-file env var, `DATABASE_URL`, or that carries a database/Xata URL
/// or userinfo-bearing URL is dropped whole rather than partially masked. A
/// traceback line that merely says `modal.exception.NotFoundError` survives; a
/// line echoing a secret dict does not.
pub(crate) fn redact_sidecar_stderr(raw: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line = if line_names_a_secret(trimmed) {
            "[redacted: line named a secret]".to_owned()
        } else {
            truncate_chars(trimmed, STDERR_TAIL_LINE_CHARS)
        };
        kept.push(line);
        if kept.len() >= STDERR_TAIL_LINES {
            break;
        }
    }
    kept.reverse();
    truncate_chars(&kept.join(" | "), STDERR_TAIL_CHARS)
}

fn line_names_a_secret(line: &str) -> bool {
    if SECRET_ALLOWLIST.iter().any(|name| line.contains(name)) {
        return true;
    }
    if line.contains("DATABASE_URL")
        || line.contains(SECRET_FILE_ENV)
        || line.contains("MODAL_TOKEN")
        || line.contains("INFISICAL_")
        || line.contains("XATA_")
        || line.contains("RAILWAY_")
        || line.contains("dev_login")
    {
        return true;
    }
    ["postgres://", "postgresql://", "mysql://", "xata.sh"]
        .iter()
        .any(|marker| line.contains(marker))
        || userinfo_url(line)
}

/// `scheme://user:password@host` — credentials embedded in a URL.
fn userinfo_url(line: &str) -> bool {
    line.split("://").skip(1).any(|rest| {
        rest.split(['/', ' ', '"', '\''])
            .next()
            .is_some_and(|authority| authority.contains('@'))
    })
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let kept = value.chars().take(limit).collect::<String>();
    format!("{kept}…")
}

fn with_stderr_tail(detail: String, stderr: &str) -> String {
    let tail = redact_sidecar_stderr(stderr);
    if tail.is_empty() {
        detail
    } else {
        format!("{detail}; sidecar stderr (redacted): {tail}")
    }
}

async fn run_sidecar(
    verb: &str,
    mut command: Command,
    payload: &[u8],
) -> Result<serde_json::Value> {
    // Dropping the timed-out future must not leave a bake running unattended.
    command.kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        StackErrorCode::HostedSdkUnavailable.error(
            if error.kind() == std::io::ErrorKind::NotFound {
                "uv is not installed on PATH".to_owned()
            } else {
                format!("could not start the Modal sidecar: {error}")
            },
        )
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload).await?;
        stdin.shutdown().await?;
    }
    let deadline = sidecar_deadline(verb);
    let output = match tokio::time::timeout(deadline, child.wait_with_output()).await {
        Ok(output) => output?,
        Err(_) => {
            return Err(StackErrorCode::HostedSidecarTimeout.error(format!(
                "the Modal sidecar did not finish `{verb}` within {}s and was killed; set `{SIDECAR_TIMEOUT_ENV}` to allow longer",
                deadline.as_secs()
            )));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let parsed = serde_json::from_str::<serde_json::Value>(line).ok();
    if let Some(response) = &parsed
        && response.get("ok") == Some(&serde_json::Value::Bool(true))
    {
        return Ok(response.clone());
    }
    // The sidecar wraps its whole body, so a structured failure line proves the
    // script ran: only a missing toolchain leaves stdout without one.
    let Some(response) = parsed else {
        return Err(StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(
            format!("uv, Python 3.12, or the Modal SDK could not run `{verb}`"),
            &stderr,
        )));
    };
    let detail = response
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("the Modal sidecar reported a failure without a message");
    if response.get("kind").and_then(serde_json::Value::as_str) == Some("sdk_unavailable") {
        return Err(StackErrorCode::HostedSdkUnavailable
            .error(with_stderr_tail(detail.to_owned(), &stderr)));
    }
    Err(StackErrorCode::HostedSidecarFailed.error(with_stderr_tail(
        format!("the Modal sidecar failed `{verb}`: {detail}"),
        &stderr,
    )))
}

fn sidecar_command(verb: &str) -> Result<Command> {
    if let Some(path) = std::env::var_os(SIDECAR_PATH_ENV) {
        let path = PathBuf::from(path);
        if path.is_file() {
            let mut command = Command::new(path);
            command.arg(verb);
            return Ok(command);
        }
        return Err(StackErrorCode::HostedSdkUnavailable.error(format!(
            "hosted Modal sidecar `{}` is missing",
            path.display()
        )));
    }
    let script = resolve_sidecar_script()?;
    let mut command = Command::new("uv");
    command
        .args(["run", "--with", "modal", "--python", "3.12"])
        .arg(script)
        .arg(verb);
    Ok(command)
}

fn resolve_sidecar_script() -> Result<PathBuf> {
    resolve_sidecar_script_from(&sidecar_search_paths(), &embedded_sidecar_cache_dir())
}

fn sidecar_search_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py")];
    if let Ok(executable) = std::env::current_exe()
        && let Some(parent) = executable.parent()
    {
        paths.push(parent.join("modal_sidecar.py"));
        paths.push(parent.join("python/modal_sidecar.py"));
        if let Some(prefix) = parent.parent() {
            paths.push(prefix.join("share/repobox/python/modal_sidecar.py"));
        }
    }
    paths
}

fn embedded_sidecar_cache_dir() -> PathBuf {
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(cache).join("repobox/modal-sidecar");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".cache/repobox/modal-sidecar");
    }
    std::env::temp_dir().join("repobox-modal-sidecar")
}

fn resolve_sidecar_script_from(candidates: &[PathBuf], cache_dir: &Path) -> Result<PathBuf> {
    if let Some(path) = candidates.iter().find(|path| path.is_file()) {
        return Ok(path.clone());
    }
    materialize_embedded_sidecar(cache_dir)
}

fn materialize_embedded_sidecar(directory: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(directory).map_err(sidecar_cache_error)?;
    let digest = Sha256::digest(EMBEDDED_SIDECAR.as_bytes());
    let path = directory.join(format!("modal_sidecar-{}.py", hex::encode(&digest[..16])));
    if path.is_file() {
        write_embedded_image(directory)?;
        return Ok(path);
    }
    let temporary = directory.join(format!(
        "modal_sidecar-{}.tmp-{}",
        hex::encode(&digest[..16]),
        uuid::Uuid::new_v4()
    ));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(EMBEDDED_SIDECAR.as_bytes())?;
        file.sync_all()?;
        match std::fs::rename(&temporary, &path) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                if path.is_file() { Ok(()) } else { Err(error) }
            }
        }
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(sidecar_cache_error)?;
    write_embedded_image(directory)?;
    Ok(path)
}

fn write_embedded_image(directory: &Path) -> Result<()> {
    let path = directory.join("image.py");
    if std::fs::read_to_string(&path).ok().as_deref() == Some(EMBEDDED_IMAGE) {
        return Ok(());
    }
    let temporary = directory.join(format!("image-{}.tmp", uuid::Uuid::new_v4()));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(EMBEDDED_IMAGE.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(sidecar_cache_error)
}

fn sidecar_cache_error(error: std::io::Error) -> repobox_core::RepoboxError {
    StackErrorCode::HostedSdkUnavailable
        .error(format!("could not cache the hosted Modal sidecar: {error}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        CONTROL_TIMEOUT_SECONDS, CREATE_TIMEOUT_SECONDS, EMBEDDED_IMAGE, EMBEDDED_SIDECAR,
        STDERR_TAIL_LINES, materialize_embedded_sidecar, redact_sidecar_stderr,
        resolve_sidecar_script, resolve_sidecar_script_from, sidecar_deadline,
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
            sidecar_deadline("terminate").as_secs(),
            CONTROL_TIMEOUT_SECONDS
        );
        assert_eq!(
            sidecar_deadline("reserve").as_secs(),
            CONTROL_TIMEOUT_SECONDS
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
}
