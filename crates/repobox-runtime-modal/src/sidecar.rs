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
use crate::supervisor::SUPERVISOR_GENERATED_NAMES;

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
/// Ceiling on the liveness poll a **read** surface makes.
///
/// `stack status` is a bounded read: before liveness it cost one HTTP probe
/// with a 10s request timeout and nothing else. A control-plane poll under the
/// ordinary 300s control deadline would let a hung sidecar — or a cold `uv`
/// cache resolving `--with modal` — hold a status call for five minutes. The
/// poll is allowed to fail: an unanswered poll is `Liveness::Unknown`, which is
/// the honest answer, so a short ceiling costs a verdict rather than the truth.
const STATUS_LIVENESS_TIMEOUT_SECONDS: u64 = 15;
/// Bounds on the sidecar stderr tail surfaced in an error envelope.
const STDERR_TAIL_LINES: usize = 12;
const STDERR_TAIL_LINE_CHARS: usize = 200;
const STDERR_TAIL_CHARS: usize = 1_200;
/// What a whole line becomes when it names a secret. One constant so the tail
/// and the log stream cannot disagree about it.
const REDACTED_LINE: &str = "[redacted: line named a secret]";
/// What a value introduced by a credential *header* becomes. Distinct from
/// `[redacted: token]` so a reader can tell "this was masked because of the
/// word before it" from "this was masked because of its own shape".
const REDACTED_CREDENTIAL: &str = "[redacted: credential]";
/// What a bare, high-entropy value becomes. Named separately because it is the
/// only mask that fires on entropy alone, and a reader deserves to know that a
/// checksum-shaped token may have been caught by it.
const REDACTED_ENTROPY: &str = "[redacted: high-entropy value]";
/// Cap on one streamed sandbox log line. Long enough for a real traceback
/// frame or a JSON access-log record, short enough that a runaway line cannot
/// blow up an agent's stream buffer.
const LOG_LINE_MAX_CHARS: usize = 4_096;
/// How much of a streaming verb's stderr is retained for an error envelope.
/// The tail is bounded again by [`redact_sidecar_stderr`]; this only stops an
/// unbounded read.
const STREAMED_STDERR_CAPTURE_BYTES: u64 = 64 * 1024;
/// Provider token prefixes that identify a credential by shape, not by name.
/// Modal (`ak-`/`as-`), GitHub, OpenAI-style, Slack, `DigitalOcean`, and `eyJ`
/// — the base64url of `{"`, which is how every JWT header starts.
const TOKEN_PREFIXES: [&str; 12] = [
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
    "eyJ",
];

/// Minimum length of a bare alphanumeric run treated as a credential by
/// entropy alone. The launcher's own generated values are the floor this has to
/// clear: `MINIO_ROOT_PASSWORD` and `DEV_LOGIN_SECRET` are `random_token(24)`,
/// i.e. 48 hex characters.
const HIGH_ENTROPY_MIN_CHARS: usize = 32;

/// Punctuation stripped from both ends of a token before it is classified, and
/// put back afterwards: `(PEPPER_API_URL=…)` must not lose its parenthesis just
/// because the value inside it was masked.
const TOKEN_TRIM: [char; 7] = ['"', '\'', '(', ')', ',', ';', '`'];

/// Header and banner names whose credential is the **next** whitespace-separated
/// token rather than part of the same one.
///
/// A closed list rather than [`name_is_secret_ish`]: this rule masks a token
/// purely because of the word before it, so a loose match here would eat the
/// word after every ordinary `[supervisor] session: starting` diagnostic. These
/// are the shapes that actually appear in the surfaces repobox streams — HTTP
/// request/response headers in `nginx-access.log` and `nginx.log`, and the
/// `MinIO` startup banner in `minio.log`.
const CREDENTIAL_INTRODUCERS: [&str; 13] = [
    "accesskey",
    "apikey",
    "api-key",
    "authorization",
    "cookie",
    "passwd",
    "password",
    "proxy-authorization",
    "rootpass",
    "rootuser",
    "secretkey",
    "set-cookie",
    "x-api-key",
];

/// Allowlisted names that carry no credential material at all: two service
/// URLs, a cookie's *name*, a redirect URI, an SSO provider list and an SSO
/// redirect URI.
///
/// They stay in [`SECRET_ALLOWLIST`] because that list decides what the
/// launcher injects, not what a log line may say. Treating a mention of one as
/// a reason to delete a whole log line is what made the certified supervisor's
/// own `[supervisor] starting frontend (next start, PEPPER_API_URL=…)` line
/// disappear. Layer two still masks their assigned values.
const NON_CREDENTIAL_ALLOWLIST_NAMES: [&str; 6] = [
    "NEXT_PUBLIC_WORKOS_REDIRECT_URI",
    "PEPPER_API_URL",
    "NEURA_API_BASE_URL",
    "WORKOS_COOKIE_NAME",
    "WORKOS_SSO_PROVIDERS",
    "WORKOS_SSO_REDIRECT_URI",
];

/// Names that must never be inside a sandbox or a sidecar's output at all, so
/// a bare *mention* is enough to drop the line: the host's own control-plane
/// and secret-store credentials, and the post-allowlist secret tempfile.
const DENIED_NAME_MARKERS: [&str; 6] = [
    "MODAL_TOKEN",
    "INFISICAL_",
    "XATA_",
    "RAILWAY_",
    "dev_login",
    SECRET_FILE_ENV,
];

/// URL schemes and hosts that carry a credential in the string itself.
const CREDENTIAL_URL_MARKERS: [&str; 4] = ["postgres://", "postgresql://", "mysql://", "xata.sh"];

pub async fn invoke(verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
    invoke_within(verb, request, sidecar_deadline(verb)).await
}

/// [`invoke`] with an explicit deadline, for a caller that is cheaper than the
/// verb's default budget allows — see [`status_liveness_deadline`].
pub(crate) async fn invoke_within(
    verb: &str,
    request: &serde_json::Value,
    deadline: Duration,
) -> Result<serde_json::Value> {
    invoke_with_secret_file_within(verb, request, None, deadline).await
}

pub async fn invoke_with_secret_file(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
) -> Result<serde_json::Value> {
    invoke_with_secret_file_within(verb, request, secret_file, sidecar_deadline(verb)).await
}

async fn invoke_with_secret_file_within(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
    deadline: Duration,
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
    let result = run_sidecar(verb, command, &payload, deadline).await;
    if let Some(path) = secret_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// How long the sidecar may run before the child is killed and the call fails.
pub(crate) fn sidecar_deadline(verb: &str) -> Duration {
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

/// The bound a read surface's liveness poll runs under.
///
/// The minimum of the ordinary control deadline and
/// [`STATUS_LIVENESS_TIMEOUT_SECONDS`], so `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`
/// can still make it *shorter* — an operator can tighten a read surface but
/// cannot accidentally unbound one by raising the launch budget.
pub(crate) fn status_liveness_deadline() -> Duration {
    sidecar_deadline("poll").min(Duration::from_secs(STATUS_LIVENESS_TIMEOUT_SECONDS))
}

/// A bounded, secret-redacted tail of the sidecar's stderr.
///
/// Two layers, the same two every hosted log line goes through
/// ([`redact_log_line`]): [`line_names_a_secret`] drops whole lines that assign
/// a credential-bearing name a value, mention a denied name, or carry a
/// database/userinfo URL. Every surviving line then goes through
/// [`redact_secret_values`], which masks credential-shaped *values* a name list
/// cannot see (`AuthError: token ak-…` names nothing). A traceback line that
/// merely says `modal.exception.NotFoundError` survives intact.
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
        // The name check runs on the *whole* line before truncation, so a
        // secret name past the per-line cap still drops the line; the truncated
        // remainder then goes through the same redactor everything else does.
        let line = if line_names_a_secret(trimmed) {
            REDACTED_LINE.to_owned()
        } else {
            redact_log_line(&truncate_chars(trimmed, STDERR_TAIL_LINE_CHARS))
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

/// The one redactor every line that leaves a sandbox or a sidecar goes through.
///
/// Two layers, the same two [`redact_sidecar_stderr`] has always applied:
/// a line that *assigns* a credential-bearing name a value, mentions a name the
/// sandbox is denied outright, or carries a database/userinfo URL is dropped
/// whole; every surviving line is masked by *shape*, which is what catches the
/// values a name list cannot see (`AuthError: token ak-…` names nothing).
///
/// Hosted `stack logs` sends every streamed line through this rather than
/// growing a second redactor: the sandbox's `supervisor.log` is the certified
/// entrypoint's own stdout, which prints environment composition, `psql`
/// invocations and `MinIO` startup banners, so it is exactly the surface a
/// second, weaker implementation would leak from.
///
/// What this is **not**: a literal-value redactor. It never sees the launch's
/// resolved bundle, so it recognizes credentials by name-adjacency and by
/// shape, not by comparing against the values that were injected. ADR 0001 §17
/// A5 records that deviation and what it costs.
pub(crate) fn redact_log_line(line: &str) -> String {
    if line_names_a_secret(line) {
        return REDACTED_LINE.to_owned();
    }
    redact_secret_values(line)
}

/// One sandbox log line, capped and redacted, ready to put on the wire.
pub(crate) fn redact_streamed_log_line(line: &str) -> String {
    if line_names_a_secret(line) {
        return REDACTED_LINE.to_owned();
    }
    redact_log_line(&truncate_chars(line, LOG_LINE_MAX_CHARS))
}

/// Mask credential-shaped values inside a single diagnostic string.
///
/// Used where dropping the whole string is not an option — the sidecar's own
/// structured `error` field is the only description of the failure, and it
/// reaches an error envelope and the `hosted_sandbox_unreaped` JSONL event; and
/// every hosted log line, where deleting the line is exactly the failure mode
/// this release is fixing. It masks what a name list misses: URLs carrying
/// credentials, database URLs, presigned-URL query credentials, `NAME=value`
/// for secret-ish names, provider token prefixes, the object-store key repobox
/// mints itself, and bare high-entropy values.
///
/// Whitespace is preserved byte for byte. Splitting on whitespace is how shape
/// masking finds token boundaries, but rejoining on a single space is not part
/// of that: it destroys the indentation of every traceback frame and the column
/// alignment of `nginx-access.log`, in lines that hold no secret at all.
pub(crate) fn redact_secret_values(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut expecting_credential = false;
    let mut rest = text;
    while !rest.is_empty() {
        let gap = rest
            .find(|character: char| !character.is_whitespace())
            .unwrap_or(rest.len());
        output.push_str(&rest[..gap]);
        rest = &rest[gap..];
        if rest.is_empty() {
            break;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        rest = &rest[end..];
        if expecting_credential {
            // `Authorization: Bearer <value>` puts a scheme word between the
            // header and its credential; the value is the token after it.
            if is_auth_scheme(token) {
                output.push_str(token);
                continue;
            }
            output.push_str(REDACTED_CREDENTIAL);
            expecting_credential = false;
            continue;
        }
        output.push_str(&redact_secret_token(token));
        expecting_credential = token_introduces_a_credential(token);
    }
    output
}

fn redact_secret_token(token: &str) -> String {
    let lead = token.len() - token.trim_start_matches(TOKEN_TRIM).len();
    let trail = token.len() - token.trim_end_matches(TOKEN_TRIM).len();
    let Some(bare) = token
        .get(lead..token.len() - trail)
        .filter(|bare| !bare.is_empty())
    else {
        return token.to_owned();
    };
    let (prefix, suffix) = (&token[..lead], &token[token.len() - trail..]);
    let wrap = |mask: &str| format!("{prefix}{mask}{suffix}");
    if CREDENTIAL_URL_MARKERS
        .iter()
        .any(|marker| bare.contains(marker))
    {
        return wrap("[redacted: database url]");
    }
    if userinfo_url(bare) {
        return wrap("[redacted: url with credentials]");
    }
    if let Some(masked) = redact_query_credentials(bare) {
        return wrap(&masked);
    }
    if let Some((name, value)) = split_assignment(bare)
        && !value.is_empty()
        && name_is_secret_ish(name)
    {
        return wrap(&format!("{name}=[redacted]"));
    }
    if TOKEN_PREFIXES
        .iter()
        .any(|prefix| bare.len() > prefix.len() + 4 && bare.starts_with(prefix))
        || is_minted_object_store_key(bare)
    {
        return wrap("[redacted: token]");
    }
    if is_high_entropy_value(bare) {
        return wrap(REDACTED_ENTROPY);
    }
    token.to_owned()
}

/// Mask the credential-bearing parameters of a presigned URL in place.
///
/// `nginx-access.log` is a first-class log source and every `MinIO` browser
/// upload it records is a SigV4-presigned URL: `X-Amz-Signature` is the
/// credential, and `X-Amz-Credential` names the access key. Masking the two
/// parameters rather than the whole token keeps the request line — method,
/// path, status — which is the reason to read that log at all.
fn redact_query_credentials(token: &str) -> Option<String> {
    let (target, query) = token.split_once('?')?;
    if !target.contains("://") && !target.starts_with('/') {
        return None;
    }
    let mut masked_any = false;
    let masked = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if !value.is_empty() && name_is_secret_ish(name) => {
                masked_any = true;
                format!("{name}=[redacted]")
            }
            _ => pair.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("&");
    masked_any.then(|| format!("{target}?{masked}"))
}

/// The `MinIO` access key repobox mints for every launch: `rbx` plus the hex of
/// `random_token(8)` (`crate::supervisor`). The prefix exists to make a sandbox
/// credential recognizable in a `MinIO` audit log, which makes it recognizable
/// here too — and it is 19 characters, far under any entropy threshold.
fn is_minted_object_store_key(bare: &str) -> bool {
    let Some(suffix) = bare.strip_prefix("rbx") else {
        return false;
    };
    suffix.len() >= 12 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A bare value long and mixed enough that nothing but a credential looks like
/// it: 32+ characters, alphanumeric only, carrying both digits and letters.
///
/// This is the rule that catches the values a name list cannot: the launcher's
/// own `MINIO_ROOT_PASSWORD` and `DEV_LOGIN_SECRET` are 48 hex characters, and
/// `mc alias set …` prints them with no name anywhere on the line.
///
/// The cost, stated: a 32+ character checksum, a git object id, or an opaque
/// request id is masked too. That is the trade a shape rule makes, and it is
/// the right side of it — the alternative is a launch-generated root password
/// on an agent's stdout.
fn is_high_entropy_value(bare: &str) -> bool {
    bare.len() >= HIGH_ENTROPY_MIN_CHARS
        && bare.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && bare.bytes().any(|byte| byte.is_ascii_digit())
        && bare.bytes().any(|byte| byte.is_ascii_alphabetic())
}

/// Whether this token's credential is the *next* token.
fn token_introduces_a_credential(token: &str) -> bool {
    let bare = token.trim_matches(TOKEN_TRIM);
    if is_auth_scheme(bare) {
        return true;
    }
    let Some(name) = bare.strip_suffix([':', '=']) else {
        return false;
    };
    CREDENTIAL_INTRODUCERS.contains(&name.to_ascii_lowercase().as_str())
}

/// An HTTP auth scheme word, which sits between the header and its credential.
fn is_auth_scheme(token: &str) -> bool {
    matches!(
        token.trim_matches(TOKEN_TRIM).to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "digest"
    )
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
        || SUPERVISOR_GENERATED_NAMES
            .iter()
            .any(|generated| upper.contains(generated))
        || upper.contains(SECRET_FILE_ENV)
        || [
            "TOKEN",
            "SECRET",
            "PASSWORD",
            "PASSWD",
            "PASSPHRASE",
            "APIKEY",
            "API_KEY",
            "AUTHORIZATION",
            "CREDENTIAL",
            "SIGNATURE",
            "SESSION",
            "COOKIE",
            "ROOT_USER",
            "ROOTUSER",
            "ROOT_PASS",
            "ROOTPASS",
        ]
        .iter()
        .any(|marker| upper.contains(marker))
        || upper.ends_with("_KEY")
        || upper.contains("DATABASE_URL")
        || upper.contains("INFISICAL_")
        || upper.contains("XATA_")
        || upper.contains("RAILWAY_")
        || upper.contains("DEV_LOGIN")
}

/// Every name whose *assignment* is reason enough to delete the whole line.
///
/// The allowlist minus its non-credential entries, plus the names the launcher
/// generates itself and `DATABASE_URL`, which is composed rather than injected.
fn credential_names() -> impl Iterator<Item = &'static str> {
    SECRET_ALLOWLIST
        .iter()
        .copied()
        .filter(|name| !NON_CREDENTIAL_ALLOWLIST_NAMES.contains(name))
        .chain(SUPERVISOR_GENERATED_NAMES.iter().copied())
        .chain(std::iter::once("DATABASE_URL"))
}

/// Whether a whole line must be dropped rather than masked.
///
/// Three reasons, and *naming* a secret is deliberately not one of them. The
/// certified supervisor's own diagnostics are name-dense — `FATAL:
/// NEURA_MODAL_DB=xata requires DATABASE_URL from the launcher`, `WARNING no
/// HARNESS_REPO_TOKEN/GITHUB_TOKEN — private git deps will fail` — and dropping
/// those deletes exactly the lines `hosted_sandbox_exited` and
/// `hosted_not_ready_timeout` send an agent to `stack logs` to read. A name
/// with no value next to it carries nothing.
fn line_names_a_secret(line: &str) -> bool {
    // A URL that carries its own credentials, wherever it appears.
    if CREDENTIAL_URL_MARKERS
        .iter()
        .any(|marker| line.contains(marker))
        || userinfo_url(line)
    {
        return true;
    }
    // A name the sandbox is denied outright: the host's control-plane and
    // secret-store credentials have no business being mentioned at all.
    if DENIED_NAME_MARKERS
        .iter()
        .any(|marker| line.contains(marker))
    {
        return true;
    }
    // A credential name standing next to a value.
    credential_names().any(|name| line_assigns_a_value(line, name))
}

/// Whether `name` appears in `line` followed by an assigned value.
///
/// `NAME=v`, `NAME: v`, `'NAME': 'v'` and `"NAME":"v"` all count — the quoting a
/// JSON body or a Python `repr` adds is skipped on both sides of the separator.
/// `NAME` followed by prose does not.
fn line_assigns_a_value(line: &str, name: &str) -> bool {
    let mut rest = line;
    while let Some(index) = rest.find(name) {
        let after = &rest[index + name.len()..];
        if assigns_a_value(after) {
            return true;
        }
        rest = after;
    }
    false
}

fn assigns_a_value(after: &str) -> bool {
    const QUOTING: [char; 4] = ['"', '\'', ' ', '\t'];
    let after = after.trim_start_matches(QUOTING);
    after
        .strip_prefix(['=', ':'])
        .is_some_and(|value| !value.trim_start_matches(QUOTING).is_empty())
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
    deadline: Duration,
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

/// Run a sidecar verb that answers with a JSONL **stream** instead of one line.
///
/// `run_sidecar` buffers everything and reads the last line, which cannot
/// serve `stack logs --follow`: the point there is that lines reach the agent
/// while the sandbox is still writing them. This reads stdout incrementally and
/// hands each parsed object to `on_event` as it arrives.
///
/// `keep_stdin_open` is the follow-cancel channel ADR 0001 §11 asks for. The
/// sidecar reads its request as one line and then treats the rest of stdin as a
/// cancel signal: closing this pipe makes it `terminate()` the **remote** exec
/// rather than the sandbox, and without killing this process group (which
/// would not stop the remote exec and could signal a recycled pid). The group
/// kill stays as the backstop for a sidecar that ignores the EOF.
///
/// `deadline` is `None` for a follow, which is unbounded by construction; the
/// operator's `interrupt` is what ends it. That interrupt is handled here
/// rather than by dropping this future, because dropping it would take the
/// process-group kill path — the one thing the ADR rules out as a follow
/// cancel. Instead the pipe is closed, the sidecar is given a bounded grace to
/// cancel the remote exec and exit on its own, and only a sidecar that ignores
/// that is signalled.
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
    let payload = serde_json::to_vec(request).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_sidecar_encode_failed",
            error.to_string(),
        )
    })?;
    let mut command = sidecar_command(verb)?;
    command
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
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
    // Declared after `child` so it drops before it: an interrupt that drops
    // this whole future still signals the group while the leader is unreaped.
    #[cfg(unix)]
    let mut group = SidecarProcessGroup::new(child.id());
    let mut stdin = child.stdin.take();
    if let Some(pipe) = stdin.as_mut() {
        pipe.write_all(&payload).await?;
        // The streaming protocol is one request *line*: the sidecar reads a
        // line rather than to EOF precisely so the pipe can stay open.
        pipe.write_all(b"\n").await?;
        pipe.flush().await?;
    }
    if !keep_stdin_open && let Some(mut pipe) = stdin.take() {
        pipe.shutdown().await?;
    }
    let stderr = child.stderr.take();
    let capture = tokio::spawn(async move {
        let mut buffer = Vec::new();
        if let Some(pipe) = stderr {
            let _ = tokio::io::AsyncReadExt::take(pipe, STREAMED_STDERR_CAPTURE_BYTES)
                .read_to_end(&mut buffer)
                .await;
        }
        buffer
    });
    let progress = StreamProgress::default();
    let stdout = child.stdout.take();
    let ending = {
        let stream = stream_sidecar(verb, stdout, &progress, on_event);
        tokio::pin!(stream);
        tokio::pin!(interrupt);
        if let Some(deadline) = deadline {
            tokio::select! {
                streamed = tokio::time::timeout(deadline, &mut stream) => match streamed {
                    Ok(streamed) => { streamed?; StreamEnd::Finished }
                    Err(_) => StreamEnd::TimedOut,
                },
                () = &mut interrupt => StreamEnd::Interrupted,
            }
        } else {
            tokio::select! {
                streamed = &mut stream => { streamed?; StreamEnd::Finished }
                () = &mut interrupt => StreamEnd::Interrupted,
            }
        }
    };
    if matches!(ending, StreamEnd::TimedOut) {
        #[cfg(unix)]
        {
            group.kill();
            group.disarm();
        }
        let _ = child.kill().await;
        capture.abort();
        return Err(StackErrorCode::HostedSidecarTimeout.error(format!(
            "the Modal sidecar did not finish `{verb}` within {}s and its process group was killed; set `{SIDECAR_TIMEOUT_ENV}` to allow longer",
            deadline.map_or(0, |deadline| deadline.as_secs())
        )));
    }
    let interrupted = matches!(ending, StreamEnd::Interrupted);
    // Closing stdin is the cancel: the sidecar reads the rest of the pipe and
    // turns EOF into `terminate()` on the remote exec.
    drop(stdin);
    let status = if let Ok(status) = tokio::time::timeout(FOLLOW_CANCEL_GRACE, child.wait()).await {
        status.ok()
    } else {
        // The sidecar ignored the closed pipe. Only now is the group kill
        // warranted, and it is a backstop against a leaked `uv` on this host,
        // not a way to cancel the remote exec.
        #[cfg(unix)]
        {
            group.kill();
            group.disarm();
        }
        let _ = child.kill().await;
        None
    };
    #[cfg(unix)]
    group.disarm();
    let stderr = capture.await.unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr);
    let StreamProgress { events, failure } = progress;
    if let Some(failure) = failure.into_inner() {
        return Err(sidecar_failure(verb, &failure, &stderr));
    }
    // A cancelled follow ends however the operator ended it: neither a missing
    // toolchain nor a non-zero sidecar exit can be concluded from it.
    if interrupted {
        return Ok(StreamOutcome { interrupted: true });
    }
    if events.get() == 0 {
        return Err(StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(
            format!("uv, Python 3.12, or the Modal SDK could not run `{verb}`"),
            &stderr,
        )));
    }
    if !status.is_some_and(|status| status.success()) {
        return Err(StackErrorCode::HostedSidecarFailed.error(with_stderr_tail(
            format!("the Modal sidecar exited non-zero after streaming `{verb}`"),
            &stderr,
        )));
    }
    Ok(StreamOutcome { interrupted: false })
}

/// How long a cancelled follow waits for the sidecar to act on the closed pipe
/// before the process-group backstop fires.
const FOLLOW_CANCEL_GRACE: Duration = Duration::from_secs(5);

/// How the streaming loop stopped, before any cleanup.
enum StreamEnd {
    Finished,
    Interrupted,
    TimedOut,
}

/// How a streamed sidecar run ended.
pub(crate) struct StreamOutcome {
    /// The operator ended it, rather than the sidecar finishing.
    pub(crate) interrupted: bool,
}

/// What a streamed run has produced so far.
///
/// Interior mutability because the streaming future is raced against the
/// interrupt: on cancel that future is dropped mid-flight, and the counts it
/// had accumulated still have to be readable.
#[derive(Default)]
struct StreamProgress {
    events: std::cell::Cell<usize>,
    /// The sidecar's own structured failure line, if it emitted one.
    failure: std::cell::RefCell<Option<serde_json::Value>>,
}

async fn stream_sidecar<F>(
    verb: &str,
    stdout: Option<tokio::process::ChildStdout>,
    progress: &StreamProgress,
    mut on_event: F,
) -> Result<()>
where
    F: FnMut(&serde_json::Value) -> Result<()>,
{
    use tokio::io::AsyncBufReadExt as _;

    let Some(stdout) = stdout else {
        return Err(StackErrorCode::HostedSdkUnavailable
            .error(format!("the Modal sidecar produced no stdout for `{verb}`")));
    };
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        // Non-JSON noise on stdout is ignored rather than fatal: it proves the
        // script ran, and a warning printed by `uv` must not end a follow.
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        progress.events.set(progress.events.get().saturating_add(1));
        if value.get("ok") != Some(&serde_json::Value::Bool(true)) {
            *progress.failure.borrow_mut() = Some(value);
            return Ok(());
        }
        on_event(&value)?;
    }
    Ok(())
}

/// Turn the sidecar's structured failure line into a catalog error.
///
/// Shared with the buffered path's policy: `str(exc)` is provider-controlled
/// text, so it is masked on the same terms as stderr before it can reach an
/// error envelope.
fn sidecar_failure(verb: &str, failure: &serde_json::Value, stderr: &str) -> RepoboxError {
    let detail = redact_secret_values(
        failure
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("the Modal sidecar reported a failure without a message"),
    );
    if failure.get("kind").and_then(serde_json::Value::as_str) == Some("sdk_unavailable") {
        return StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(detail, stderr));
    }
    StackErrorCode::HostedSidecarFailed.error(with_stderr_tail(
        format!("the Modal sidecar failed `{verb}`: {detail}"),
        stderr,
    ))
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
        LOG_LINE_MAX_CHARS, REDACTED_LINE, STATUS_LIVENESS_TIMEOUT_SECONDS, STDERR_TAIL_CHARS,
        STDERR_TAIL_LINE_CHARS, STDERR_TAIL_LINES, materialize_embedded_sidecar,
        redact_secret_values, redact_sidecar_stderr, redact_streamed_log_line,
        resolve_sidecar_script, resolve_sidecar_script_from, sidecar_deadline,
        status_liveness_deadline,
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
    #[test]
    fn a_runaway_log_line_is_capped_at_the_log_limit_not_the_stderr_limit() {
        let long = "x".repeat(LOG_LINE_MAX_CHARS * 2);
        let capped = redact_streamed_log_line(&long);
        assert_eq!(capped.chars().count(), LOG_LINE_MAX_CHARS + 1);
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
}
