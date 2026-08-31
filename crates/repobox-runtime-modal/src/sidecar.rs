use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
/// Provider token prefixes that identify a credential by shape, not by name.
/// Modal (`ak-`/`as-`), GitHub, OpenAI-style, Slack, `DigitalOcean`.
const TOKEN_PREFIXES: [&str; 11] = [
    "ak-",
    "as-",
    "ghp_",
    "ghp-",
    "gho_",
    "ghs_",
    "github_pat_",
    "sk-",
    "xoxb-",
    "xoxp-",
    "dop_v1_",
];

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
/// Two layers. Name-list filtering drops whole lines that name an allowlisted
/// secret, the secret-file env var, `DATABASE_URL`, or that carry a
/// database/Xata URL or userinfo-bearing URL. Every surviving line then goes
/// through [`redact_secret_values`], which masks credential-shaped *values* a
/// name list cannot see (`AuthError: token ak-…` names nothing). A traceback
/// line that merely says `modal.exception.NotFoundError` survives intact.
///
/// The tail is the *newest* lines: the exception type and message are the last
/// thing a Python traceback prints, so the character budget is spent from the
/// end backwards and older lines are dropped when it runs out.
pub(crate) fn redact_sidecar_stderr(raw: &str) -> String {
    const SEPARATOR: &str = " | ";
    let mut kept: Vec<String> = Vec::new();
    let mut budget = STDERR_TAIL_CHARS;
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line = if line_names_a_secret(trimmed) {
            "[redacted: line named a secret]".to_owned()
        } else {
            redact_secret_values(&truncate_chars(trimmed, STDERR_TAIL_LINE_CHARS))
        };
        let separator = if kept.is_empty() { 0 } else { SEPARATOR.len() };
        let cost = line.chars().count() + separator;
        if cost > budget {
            // The newest line alone can exceed the budget; keep a prefix of it
            // rather than returning nothing at all.
            if kept.is_empty() {
                kept.push(truncate_chars(&line, budget));
            }
            break;
        }
        budget -= cost;
        kept.push(line);
        if kept.len() >= STDERR_TAIL_LINES {
            break;
        }
    }
    kept.reverse();
    kept.join(SEPARATOR)
}

/// Mask credential-shaped values inside a single diagnostic string.
///
/// Used where dropping the whole string is not an option — the sidecar's own
/// structured `error` field is the only description of the failure, and it
/// reaches an error envelope and the `hosted_sandbox_unreaped` JSONL event. It
/// masks what a name list misses: URLs carrying credentials, database URLs,
/// `NAME=value` for secret-ish names, and provider token prefixes.
pub(crate) fn redact_secret_values(text: &str) -> String {
    text.split_whitespace()
        .map(redact_secret_token)
        .collect::<Vec<_>>()
        .join(" ")
}

fn redact_secret_token(token: &str) -> String {
    let bare = token.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | ',' | ';' | '`'));
    if bare.is_empty() {
        return token.to_owned();
    }
    if ["postgres://", "postgresql://", "mysql://", "xata.sh"]
        .iter()
        .any(|marker| bare.contains(marker))
    {
        return "[redacted: database url]".to_owned();
    }
    if userinfo_url(bare) {
        return "[redacted: url with credentials]".to_owned();
    }
    if let Some((name, value)) = split_assignment(bare)
        && !value.is_empty()
        && name_is_secret_ish(name)
    {
        return format!("{name}=[redacted]");
    }
    if TOKEN_PREFIXES
        .iter()
        .any(|prefix| bare.len() > prefix.len() + 4 && bare.starts_with(prefix))
    {
        return "[redacted: token]".to_owned();
    }
    token.to_owned()
}

/// `NAME=value` and `NAME:value`, the two shapes an echoed env pair takes.
fn split_assignment(token: &str) -> Option<(&str, &str)> {
    token
        .split_once('=')
        .or_else(|| token.split_once(':'))
        .filter(|(name, _)| !name.is_empty())
}

fn name_is_secret_ish(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_ALLOWLIST
        .iter()
        .any(|allowed| upper.contains(allowed))
        || upper.contains(SECRET_FILE_ENV)
        || ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "APIKEY", "API_KEY"]
            .iter()
            .any(|marker| upper.contains(marker))
        || upper.ends_with("_KEY")
        || upper.contains("DATABASE_URL")
        || upper.contains("INFISICAL_")
        || upper.contains("XATA_")
        || upper.contains("RAILWAY_")
        || upper.contains("DEV_LOGIN")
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

/// SIGKILL the sidecar's whole process group on drop.
///
/// The production sidecar is `uv run --with modal --python 3.12 <script>`: the
/// Modal client runs in a *grandchild*, so killing the direct child leaves the
/// bake running unattended and can leave a billed sandbox whose id repobox never
/// learned. `repobox-process` solves the same problem for isolated native
/// children with `process_group(0)` at spawn plus `killpg` at teardown; this is
/// the same primitive scoped to one sidecar call.
#[cfg(unix)]
struct SidecarProcessGroup {
    leader: Option<nix::unistd::Pid>,
    armed: bool,
}

#[cfg(unix)]
impl SidecarProcessGroup {
    fn new(pid: Option<u32>) -> Self {
        Self {
            leader: pid
                .and_then(|id| i32::try_from(id).ok())
                .map(nix::unistd::Pid::from_raw),
            armed: true,
        }
    }

    fn kill(&self) {
        let Some(leader) = self.leader.filter(|_| self.armed) else {
            return;
        };
        // `getpgid(pid) == pid` proves the child is still its own group leader,
        // so a recycled pid cannot make this signal someone else's group.
        if nix::unistd::getpgid(Some(leader)).ok() != Some(leader) {
            return;
        }
        let _ = nix::sys::signal::killpg(leader, nix::sys::signal::Signal::SIGKILL);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for SidecarProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `Child::wait_with_output` by reference.
///
/// The owned version consumes the child, which would leave the timeout path
/// with nothing to signal; keeping the child borrowed lets the caller kill its
/// process group before anything reaps the leader.
async fn wait_with_piped_output(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::Output> {
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let read_stdout = async {
        if let Some(pipe) = stdout_pipe.as_mut() {
            pipe.read_to_end(&mut stdout).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let read_stderr = async {
        if let Some(pipe) = stderr_pipe.as_mut() {
            pipe.read_to_end(&mut stderr).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let (status, out, err) = tokio::join!(child.wait(), read_stdout, read_stderr);
    out?;
    err?;
    Ok(std::process::Output {
        status: status?,
        stdout,
        stderr,
    })
}

async fn run_sidecar(
    verb: &str,
    mut command: Command,
    payload: &[u8],
) -> Result<serde_json::Value> {
    #[cfg(unix)]
    command.process_group(0);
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
    // Declared after `child` so it drops *before* it: the group is signalled
    // while the leader is still unreaped, including when this whole future is
    // dropped by an interrupt.
    #[cfg(unix)]
    let mut group = SidecarProcessGroup::new(child.id());
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload).await?;
        stdin.shutdown().await?;
    }
    let deadline = sidecar_deadline(verb);
    let Ok(waited) = tokio::time::timeout(deadline, wait_with_piped_output(&mut child)).await
    else {
        // The child is still ours here — `wait_with_output` was avoided so the
        // timeout path can signal the group before anything reaps it.
        #[cfg(unix)]
        {
            group.kill();
            group.disarm();
        }
        let _ = child.kill().await;
        return Err(StackErrorCode::HostedSidecarTimeout.error(format!(
            "the Modal sidecar did not finish `{verb}` within {}s and its process group was killed; set `{SIDECAR_TIMEOUT_ENV}` to allow longer",
            deadline.as_secs()
        )));
    };
    let output = waited?;
    // The sidecar exited on its own; nothing is left to signal.
    #[cfg(unix)]
    group.disarm();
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
    // The sidecar's own `error` string is attacker- and provider-controlled: it
    // carries `str(exc)` for any uncaught exception, which is how a Modal
    // AuthError quoting a token would reach an error envelope and the
    // `hosted_sandbox_unreaped` JSONL event. Mask it on the same terms as
    // stderr before it goes anywhere.
    let detail = redact_secret_values(
        response
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("the Modal sidecar reported a failure without a message"),
    );
    if response.get("kind").and_then(serde_json::Value::as_str) == Some("sdk_unavailable") {
        return Err(StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(detail, &stderr)));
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
        STDERR_TAIL_CHARS, STDERR_TAIL_LINE_CHARS, STDERR_TAIL_LINES, materialize_embedded_sidecar,
        redact_secret_values, redact_sidecar_stderr, resolve_sidecar_script,
        resolve_sidecar_script_from, sidecar_deadline,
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
            command.env("PYTHONPATH", directory.path());
            for (name, value) in environment {
                command.env(name, value);
            }
            let response = run_python_terminate(command, request);
            assert_eq!(response, expected, "{label}");
        }

        // The two failures the reap must be able to tell apart from a missing
        // toolchain: the script ran, Modal answered, and the answer was `no`.
        for (label, request, environment, needle) in [
            (
                "a terminate Modal refused",
                r#"{"sandbox_id":"sb-3"}"#,
                vec![("STUB_TERMINATE_RAISES", "AuthError: expired")],
                "terminate failed",
            ),
            (
                "a ladder that found nothing",
                r#"{"sandbox_name":"rbx-z"}"#,
                vec![],
                "could not recover sandbox_id",
            ),
        ] {
            let mut command = python3();
            command.arg(&script).arg("terminate");
            command.env("PYTHONPATH", directory.path());
            for (name, value) in environment {
                command.env(name, value);
            }
            let response = run_python_terminate(command, request);
            assert_eq!(response["ok"], serde_json::Value::Bool(false), "{label}");
            assert_eq!(
                response["kind"], "sidecar_failed",
                "a Modal-side answer must not read as a missing toolchain: {label}"
            );
            let message = response["error"].as_str().unwrap_or_default();
            assert!(message.contains(needle), "{label}: {message}");
        }
    }

    fn python3() -> std::process::Command {
        let mut command = std::process::Command::new("python3");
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
}
