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
/// Operator override for the *remote* command's budget, in whole seconds.
/// Falls back to [`SIDECAR_TIMEOUT_ENV`] so an existing setting keeps working.
const EXEC_TIMEOUT_ENV: &str = "REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS";
/// ADR 0001 §5 budgets 45 minutes for a cold image bake plus tunnel allocation.
const CREATE_TIMEOUT_SECONDS: u64 = 2_700;
/// `reserve` and `terminate` are control-plane calls; they never bake an image.
const CONTROL_TIMEOUT_SECONDS: u64 = 300;
/// A hosted `stack exec` runs a caller-supplied command — a test suite, a
/// migration — so neither the control-plane budget nor the cold-bake budget
/// describes it, and it gets its own [`EXEC_TIMEOUT_ENV`] override.
const EXEC_TIMEOUT_SECONDS: u64 = 3_600;
/// The *remote* process carries the exec budget itself
/// (`Sandbox.exec(timeout=…)`), which bounds how long a command can keep
/// running in a billed sandbox after this host kills the sidecar — killing the
/// sidecar does not itself cancel `sandbox.exec`. The host's own deadline is that budget
/// plus a grace window, so the remote side times out first and the sidecar
/// still reports a structured failure instead of dying to a `SIGKILL` that
/// says nothing. The grace never exceeds the budget, so a deliberately tiny
/// budget stays tiny.
const EXEC_DEADLINE_GRACE_SECONDS: u64 = 30;
/// A caller's own command is not a control-plane call: if these ever converge,
/// a hosted `stack exec` starts being killed on the control budget.
const _: () = assert!(EXEC_TIMEOUT_SECONDS > CONTROL_TIMEOUT_SECONDS);
/// Bounds on the sidecar stderr tail surfaced in an error envelope.
const STDERR_TAIL_LINES: usize = 12;
const STDERR_TAIL_LINE_CHARS: usize = 200;
const STDERR_TAIL_CHARS: usize = 1_200;
/// Bound on one line of remote output forwarded to the caller.
const STREAM_LINE_CHARS: usize = 8_000;
/// Bound on one raw stdout line read from the sidecar, in bytes.
///
/// The sidecar bounds each line it emits to `SIDECAR_STREAM_LINE_CHARS`
/// characters; this is that line's JSON encoding with room for every character
/// to have escaped, so the sandbox's own bound binds first and this one only
/// catches a sidecar that ignored it. Both exist: a bound only on what is
/// *emitted* leaves the host buffering whatever arrives.
const SIDECAR_LINE_BYTES: usize = 256 * 1024;
/// The sidecar's per-line character bound (`modal_sidecar.py`
/// `STREAM_LINE_CHARS`). Wider than [`STREAM_LINE_CHARS`] on purpose: the host
/// classifies a whole line for secrets before truncating it for display, so
/// the window the classifier sees has to be wider than the display bound.
const SIDECAR_STREAM_LINE_CHARS: usize = 20_000;
/// The classifier's window must be wider than the display bound, or
/// [`redact_stream_line`] never sees a secret name the display bound cut off.
const _: () = assert!(SIDECAR_STREAM_LINE_CHARS > STREAM_LINE_CHARS);
/// A conforming sidecar's longest line must fit inside the raw byte cap even
/// when every one of its characters escapes to `\uXXXX`, or a legitimate line
/// gets cut and stops parsing as JSON.
const _: () = assert!(SIDECAR_LINE_BYTES > SIDECAR_STREAM_LINE_CHARS * 6 + 1_024);
/// Provider token prefixes that identify a credential by shape, not by name.
/// Modal (`ak-`/`as-`), GitHub, OpenAI-style (`sk-`), Stripe/WorkOS-style
/// (`sk_`/`rk_`), npm, AWS access-key ids, `GitLab`, Slack, `DigitalOcean`.
///
/// `sk_` earns its place separately from `sk-`: `WORKOS_API_KEY` is the first
/// entry of [`SECRET_ALLOWLIST`], so its live value is injected into every
/// hosted sandbox, and `stack exec -- printenv WORKOS_API_KEY` prints exactly
/// that shape. So does `NPM_TOKEN` (`npm_`).
const TOKEN_PREFIXES: &[&str] = &[
    "ak-",
    "as-",
    "ghp_",
    "ghp-",
    "gho_",
    "ghs_",
    "github_pat_",
    "sk-",
    "sk_",
    "rk_",
    "npm_",
    "glpat-",
    "AKIA",
    "ASIA",
    "xoxb-",
    "xoxp-",
    "dop_v1_",
];
/// Punctuation that wraps a token in program output: quotes, JSON and array
/// delimiters, and sentence punctuation. Trimmed before a token is classified,
/// so `{"password":` and `password=` are the same shape to the classifier.
const TOKEN_PUNCTUATION: &[char] = &['"', '\'', '(', ')', ',', ';', '`', '{', '}', '[', ']'];
/// Header names whose value is a credential no shape rule can recognize: a JWT
/// or session cookie carries no provider prefix. `curl -v`, an HTTP debug log,
/// and a failing request dump all print these, so the whole line goes.
const SECRET_HEADER_MARKERS: &[&str] = &[
    "authorization:",
    "proxy-authorization:",
    "x-api-key:",
    "x-auth-token:",
];

/// Receives one already-redacted line of remote output as it arrives.
///
/// Deliberately infallible: a caller whose own write fails records that itself
/// and keeps draining, because abandoning the pipe mid-verb would leave the
/// sidecar — and the remote command behind it — running unattended.
pub type StreamSink<'a> = &'a mut (dyn FnMut(&str, &str) + Send);

pub async fn invoke(verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
    invoke_with_secret_file(verb, request, None).await
}

/// Invoke a verb whose stdout is a stream of output lines followed by the
/// usual structured response.
///
/// Every forwarded line is redacted **here**, in the crate that owns the
/// redactor, so no caller can forget to (`redact_stream_line`).
pub async fn invoke_streaming(
    verb: &str,
    request: &serde_json::Value,
    sink: StreamSink<'_>,
) -> Result<serde_json::Value> {
    invoke_inner(verb, request, None, Some(sink)).await
}

pub async fn invoke_with_secret_file(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
) -> Result<serde_json::Value> {
    invoke_inner(verb, request, secret_file, None).await
}

async fn invoke_inner(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
    sink: Option<StreamSink<'_>>,
) -> Result<serde_json::Value> {
    invoke_uncorrected(verb, request, secret_file, sink)
        .await
        .map_err(|error| retarget_suggestion(error, verb))
}

async fn invoke_uncorrected(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
    sink: Option<StreamSink<'_>>,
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
    let result = run_sidecar(verb, command, &payload, sink).await;
    if let Some(path) = secret_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Re-aim a sidecar failure's recovery guidance at the verb that raised it.
///
/// `exec` shares `hosted_sidecar_timeout`, `hosted_sidecar_failed`, and
/// `hosted_sdk_unavailable` with `create`, whose catalog suggestions tell an
/// agent to clear the record a failed launch left behind and retry the launch.
/// A failed `exec` leaves nothing behind — the sandbox it ran in is live and
/// still recorded — so that advice destroys a working stack and then loops into
/// `hosted_stack_active`. One choke point, so no error site can forget.
fn retarget_suggestion(error: RepoboxError, verb: &str) -> RepoboxError {
    if verb != "exec" {
        return error;
    }
    match StackErrorCode::from_code(&error.code).and_then(StackErrorCode::exec_suggestion) {
        Some(suggestion) => error.with_suggestion(suggestion),
        None => error,
    }
}

/// A positive whole-second override read from `name`, if there is one.
fn configured_seconds(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
}

/// The operator override, or `default` when it is absent, non-numeric, or zero.
fn configured_deadline_seconds(default: u64) -> u64 {
    configured_seconds(SIDECAR_TIMEOUT_ENV).unwrap_or(default)
}

/// The budget handed to the *remote* process for `exec`.
///
/// A caller's own command has nothing to do with a cold image bake, so it gets
/// its own override. On the shared variable alone, an operator who lowered it
/// to fail a hung launch fast silently capped every hosted test suite, and one
/// who raised it for a bake raised every caller's command with it. The shared
/// variable stays the fallback so an existing setting keeps working.
pub(crate) fn exec_remote_timeout_seconds() -> u64 {
    configured_seconds(EXEC_TIMEOUT_ENV)
        .or_else(|| configured_seconds(SIDECAR_TIMEOUT_ENV))
        .unwrap_or(EXEC_TIMEOUT_SECONDS)
}

/// How long the sidecar may run before the child is killed and the call fails.
fn sidecar_deadline(verb: &str) -> Duration {
    let seconds = match verb {
        "create" => configured_deadline_seconds(CREATE_TIMEOUT_SECONDS),
        "exec" => {
            let budget = exec_remote_timeout_seconds();
            budget.saturating_add(budget.min(EXEC_DEADLINE_GRACE_SECONDS))
        }
        _ => configured_deadline_seconds(CONTROL_TIMEOUT_SECONDS),
    };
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

/// Redact one line of remote output on its way to the caller.
///
/// The same two-layer classifier as [`redact_sidecar_stderr`] — drop a line
/// that *names* a secret, mask credential-shaped *values* on the rest — but it
/// keeps the line's own whitespace. [`redact_secret_values`] joins on single
/// spaces, which is right for a one-line diagnostic embedded in an envelope and
/// wrong for a command's own stdout, where indentation and column alignment are
/// part of what the caller asked for.
///
/// Shape, not a name list, is what is available here *by design*: the hosted
/// exec path composes no secret bundle on the host — the sandbox already holds
/// the environment its launch injected, and materializing the host's bundle to
/// build a value-based redactor would re-create the exact defect the audit
/// found (a `stack exec` carrying the full preprod bundle). So a line that
/// merely *names* an allowlisted secret is dropped whole rather than gambled on.
/// It is **best-effort**: shape is all that is available here, and a bare value
/// with no recognizable shape — an AWS secret access key, a `SESSION_COOKIE_PASSWORD`,
/// a PEM body — survives. Agents are told so in the contract: do not `exec` a
/// command whose job is to print a secret value.
pub(crate) fn redact_stream_line(line: &str) -> String {
    // Classify the *whole* line before bounding it. Truncating first disabled
    // the drop-whole layer for exactly the lines that most needed it: a config
    // dump whose value appears early and whose `DATABASE_URL` appears past the
    // bound kept the value and lost the name that would have dropped it.
    if line_names_a_secret(line) {
        return "[redacted: line named a secret]".to_owned();
    }
    truncate_chars(&redact_values_preserving_layout(line), STREAM_LINE_CHARS)
}

/// [`redact_secret_values`] without the whitespace collapse.
fn redact_values_preserving_layout(line: &str) -> String {
    let mut redacted = String::with_capacity(line.len());
    let mut rest = line;
    let mut value_is_deferred = false;
    while !rest.is_empty() {
        let boundary = rest
            .find(|character: char| !character.is_whitespace())
            .unwrap_or(rest.len());
        redacted.push_str(&rest[..boundary]);
        rest = &rest[boundary..];
        if rest.is_empty() {
            break;
        }
        let boundary = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..boundary];
        if std::mem::take(&mut value_is_deferred) {
            redacted.push_str(&mask_deferred_value(token));
        } else {
            value_is_deferred = token_defers_its_secret_value(token);
            redacted.push_str(&redact_secret_token(token));
        }
        rest = &rest[boundary..];
    }
    redacted
}

/// Mask credential-shaped values inside a single diagnostic string.
///
/// Used where dropping the whole string is not an option — the sidecar's own
/// structured `error` field is the only description of the failure, and it
/// reaches an error envelope and the `hosted_sandbox_unreaped` JSONL event. It
/// masks what a name list misses: URLs carrying credentials, database URLs,
/// `NAME=value` for secret-ish names, and provider token prefixes.
pub(crate) fn redact_secret_values(text: &str) -> String {
    let mut redacted = Vec::new();
    let mut value_is_deferred = false;
    for token in text.split_whitespace() {
        if std::mem::take(&mut value_is_deferred) {
            redacted.push(mask_deferred_value(token));
            continue;
        }
        value_is_deferred = token_defers_its_secret_value(token);
        redacted.push(redact_secret_token(token));
    }
    redacted.join(" ")
}

/// True when a token is a secret-ish *name* whose value is the next token —
/// the `"password": "value"` shape JSON, YAML, and HTTP headers all print.
///
/// The `NAME=value` rule cannot see it: the separator ends the token, so the
/// value side is empty and the name side alone decides nothing. Any command
/// that prints JSON — a config dump, an API response, `jq`, a failing
/// assertion diff — takes this shape rather than the env-pair one.
fn token_defers_its_secret_value(token: &str) -> bool {
    split_assignment(trim_token_punctuation(token))
        .is_some_and(|(name, value)| value.is_empty() && name_is_secret_ish(name))
}

/// Mask a token that a preceding secret-ish name introduced, keeping the
/// structural punctuation around it so the surrounding JSON still reads.
fn mask_deferred_value(token: &str) -> String {
    let head = token.len() - token.trim_start_matches(is_token_punctuation).len();
    let tail = token.len() - token.trim_end_matches(is_token_punctuation).len();
    if head + tail >= token.len() {
        // Punctuation only: `"password": {` has no value to mask here.
        return token.to_owned();
    }
    format!(
        "{}[redacted]{}",
        &token[..head],
        &token[token.len() - tail..]
    )
}

fn is_token_punctuation(character: char) -> bool {
    TOKEN_PUNCTUATION.contains(&character)
}

fn trim_token_punctuation(token: &str) -> &str {
    token.trim_matches(is_token_punctuation)
}

fn redact_secret_token(token: &str) -> String {
    let bare = trim_token_punctuation(token);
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
    // Header names are case-insensitive on the wire and every client prints
    // them differently, so this one class is matched case-folded.
    let lowered = line.to_ascii_lowercase();
    if SECRET_HEADER_MARKERS
        .iter()
        .any(|marker| names_a_header(&lowered, marker))
    {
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

/// True when an already-lowercased line names `marker` as a header rather than
/// as the tail of some longer word.
///
/// Dropping a whole line is the strongest thing this redactor does, so it must
/// not fire on `test_authorization: PASSED` — silently eating a caller's test
/// results is its own kind of dishonesty. `Proxy-Authorization:` still matches
/// its own marker, which is why the list carries it separately.
fn names_a_header(lowered: &str, marker: &str) -> bool {
    lowered.match_indices(marker).any(|(index, _)| {
        !lowered[..index]
            .chars()
            .next_back()
            .is_some_and(|character| {
                character.is_alphanumeric() || character == '_' || character == '-'
            })
    })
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

/// What a completed sidecar call leaves for [`run_sidecar`] to interpret: the
/// structured response line, and stderr for the redacted tail.
struct SidecarOutput {
    /// The last non-empty stdout line — the sidecar wraps its whole body, so
    /// this is its structured response whenever the toolchain ran at all.
    response: String,
    stderr: Vec<u8>,
}

/// Read a streaming verb's stdout line by line, forwarding output as it lands.
///
/// The sidecar emits one JSON object per line: output chunks carry
/// `{stream, line}` and the final response carries `ok`. Anything else is kept
/// as the would-be response so the "no structured line at all" fall-through
/// still reports a missing toolchain rather than a silent success.
async fn stream_with_piped_output(
    child: &mut tokio::process::Child,
    sink: StreamSink<'_>,
) -> std::io::Result<SidecarOutput> {
    let stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut stderr = Vec::new();
    let mut response = String::new();
    let read_stdout = async {
        let Some(pipe) = stdout_pipe else {
            return Ok::<(), std::io::Error>(());
        };
        let mut reader = tokio::io::BufReader::new(pipe);
        let mut raw = Vec::new();
        while let Some(truncated) =
            read_capped_line(&mut reader, SIDECAR_LINE_BYTES, &mut raw).await?
        {
            if truncated {
                // A cut line is not JSON any more. Saying so on the stream is
                // the honest answer: silently keeping it would either drop the
                // command's output or let it masquerade as the structured
                // response, which is how a lost line becomes a reported success.
                sink(
                    "stderr",
                    "[sidecar: one line exceeded the host's line bound and was dropped]",
                );
                continue;
            }
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            let chunk = serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .filter(|value| value.get("ok").is_none())
                .and_then(|value| {
                    let stream = value.get("stream")?.as_str()?.to_owned();
                    let text = value.get("line")?.as_str()?.to_owned();
                    Some((stream, text))
                });
            match chunk {
                // Redacted in this crate, not at the call site: a caller that
                // forgot would publish raw sandbox output.
                Some((stream, text)) => sink(&stream, &redact_stream_line(&text)),
                None => line.clone_into(&mut response),
            }
        }
        Ok(())
    };
    let read_stderr = async {
        if let Some(pipe) = stderr_pipe.as_mut() {
            tokio::io::AsyncReadExt::read_to_end(pipe, &mut stderr).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let (status, out, err) = tokio::join!(child.wait(), read_stdout, read_stderr);
    out?;
    err?;
    status?;
    Ok(SidecarOutput { response, stderr })
}

/// Read one `\n`-terminated line into `line`, keeping at most `limit` bytes.
///
/// `tokio::io::Lines::next_line` grows a `String` with no cap, so one remote
/// line — `stack exec -- cat dist/bundle.js` on a minified artifact — became
/// one unbounded host allocation, and [`redact_stream_line`]'s character bound
/// only applied once that line, its `serde_json::Value`, and an owned copy were
/// already resident. Uniquely bad for `exec`: unlike every other verb the
/// output is caller-controlled and the budget is an hour.
///
/// Bytes past the cap are consumed and dropped rather than buffered, so the
/// line still ends where the sidecar ended it and the *next* line is read from
/// the right place. Returns `None` at end of input, otherwise whether the line
/// lost bytes to the cap — a caller must not parse a cut line, and must not
/// mistake one for the structured response.
async fn read_capped_line<R>(
    reader: &mut R,
    limit: usize,
    line: &mut Vec<u8>,
) -> std::io::Result<Option<bool>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt as _;

    line.clear();
    let mut read_anything = false;
    let mut truncated = false;
    loop {
        let (consumed, complete) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                // A last line with no trailing newline is still a line.
                return Ok(read_anything.then_some(truncated));
            }
            read_anything = true;
            let newline = available.iter().position(|byte| *byte == b'\n');
            let end = newline.unwrap_or(available.len());
            truncated |= append_capped(line, &available[..end], limit);
            (newline.map_or(end, |index| index + 1), newline.is_some())
        };
        reader.consume(consumed);
        if complete {
            return Ok(Some(truncated));
        }
    }
}

/// Append what fits, report whether anything did not.
fn append_capped(buffer: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    let room = limit.saturating_sub(buffer.len());
    let kept = room.min(chunk.len());
    buffer.extend_from_slice(&chunk[..kept]);
    kept < chunk.len()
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
    sink: Option<StreamSink<'_>>,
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
    let collect = async {
        match sink {
            Some(sink) => stream_with_piped_output(&mut child, sink).await,
            None => wait_with_piped_output(&mut child).await.map(|output| {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let response = stdout
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("")
                    .to_owned();
                SidecarOutput {
                    response,
                    stderr: output.stderr,
                }
            }),
        }
    };
    let Ok(waited) = tokio::time::timeout(deadline, collect).await else {
        // The child is still ours here — `wait_with_output` was avoided so the
        // timeout path can signal the group before anything reaps it.
        #[cfg(unix)]
        {
            group.kill();
            group.disarm();
        }
        let _ = child.kill().await;
        // Name the variable that actually governs *this* verb: `exec` has its
        // own budget, and pointing a caller at the shared one would have them
        // raise the launch budget to make a test suite fit.
        let override_env = if verb == "exec" {
            EXEC_TIMEOUT_ENV
        } else {
            SIDECAR_TIMEOUT_ENV
        };
        return Err(StackErrorCode::HostedSidecarTimeout.error(format!(
            "the Modal sidecar did not finish `{verb}` within {}s and its process group was killed; set `{override_env}` to allow longer",
            deadline.as_secs()
        )));
    };
    let output = waited?;
    // The sidecar exited on its own; nothing is left to signal.
    #[cfg(unix)]
    group.disarm();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed = serde_json::from_str::<serde_json::Value>(&output.response).ok();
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
        EXEC_DEADLINE_GRACE_SECONDS, EXEC_TIMEOUT_SECONDS, SIDECAR_LINE_BYTES,
        SIDECAR_STREAM_LINE_CHARS, STDERR_TAIL_CHARS, STDERR_TAIL_LINE_CHARS, STDERR_TAIL_LINES,
        STREAM_LINE_CHARS, materialize_embedded_sidecar, read_capped_line, redact_secret_values,
        redact_sidecar_stderr, redact_stream_line, resolve_sidecar_script,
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

    /// Remote output is what the caller asked for, so the stream redactor keeps
    /// the line's own whitespace — unlike the stderr tail, which is a one-line
    /// diagnostic embedded in an envelope.
    #[test]
    fn stream_lines_keep_their_layout_while_values_are_masked() {
        assert_eq!(
            redact_stream_line("    FAILED  tests/test_api.py::test_login   - 1 error"),
            "    FAILED  tests/test_api.py::test_login   - 1 error"
        );
        assert_eq!(
            redact_stream_line("\tAuthError: token ghp_averyrealgithubtokenvalue rejected"),
            "\tAuthError: token [redacted: token] rejected"
        );
        assert_eq!(redact_stream_line(""), "");
        assert_eq!(redact_stream_line("   "), "   ");
    }

    /// A line that *names* a secret is dropped whole. `printenv NAME` prints a
    /// bare value the name list cannot see, so the two layers are not
    /// interchangeable and both have to be on this path.
    #[test]
    fn stream_lines_that_name_a_secret_are_dropped_whole() {
        for line in [
            "GITHUB_TOKEN=ghp-canary-value",
            "connecting to postgresql://user:p4ssw0rd-canary@host:5432/db",
            "DATABASE_URL is set",
            "https://admin:hunter2@gateway.example/z",
            "SESSION_COOKIE_PASSWORD loaded",
        ] {
            assert_eq!(
                redact_stream_line(line),
                "[redacted: line named a secret]",
                "{line} was not dropped"
            );
        }
    }

    /// One pathological line must not become unbounded memory in the caller.
    #[test]
    fn stream_lines_are_bounded() {
        let redacted = redact_stream_line(&"z".repeat(STREAM_LINE_CHARS * 3));
        assert_eq!(redacted.chars().count(), STREAM_LINE_CHARS + 1);
        assert!(redacted.ends_with('…'));
    }

    /// The bound must not disable the drop-whole layer. Truncating before
    /// classifying meant a line whose value appeared early and whose secret
    /// *name* appeared past the bound kept the value and lost the name — the
    /// single-line config dump is exactly that shape.
    #[test]
    fn a_secret_name_past_the_bound_still_drops_the_whole_line() {
        let line = format!(
            "leakvalue-CANARY-abc123 {} GITHUB_TOKEN",
            "x".repeat(STREAM_LINE_CHARS + 1_000)
        );
        assert_eq!(redact_stream_line(&line), "[redacted: line named a secret]");
        // The surviving-line path is still bounded.
        let harmless = format!("value {}", "x".repeat(STREAM_LINE_CHARS + 1_000));
        assert_eq!(
            redact_stream_line(&harmless).chars().count(),
            STREAM_LINE_CHARS + 1
        );
    }

    /// A name list cannot see a bare value, and the value shapes that actually
    /// live in a hosted sandbox are wider than the Modal/GitHub/Slack set the
    /// stderr tail was written for. `WORKOS_API_KEY` is the first entry of the
    /// hosted allowlist, so `printenv WORKOS_API_KEY` prints an `sk_` value
    /// into the transcript; `NPM_TOKEN` prints an `npm_` one.
    #[test]
    fn provider_token_shapes_cover_the_keys_this_sandbox_actually_holds() {
        for (line, canary) in [
            (
                "printenv says sk_test_canary_workos_value_12345 ok",
                "canary_workos_value",
            ),
            (
                "registry auth npm_canaryregistrytoken0123",
                "canaryregistry",
            ),
            ("aws id AKIAIOSFODNN7CANARY used", "IOSFODNN7CANARY"),
            ("sts id ASIAIOSFODNN7CANARY used", "IOSFODNN7CANARY"),
            (
                "stripe rk_EXAMPLErestrictedkeynotreal used",
                "canaryrestricted",
            ),
            ("gitlab glpat-canarygitlabtoken01 used", "canarygitlabtoken"),
        ] {
            let redacted = redact_stream_line(line);
            assert!(!redacted.contains(canary), "{canary} survived: {redacted}");
            assert!(
                redacted.contains("[redacted: token]"),
                "{line} was not masked: {redacted}"
            );
        }
        // Ordinary uppercase prose must not be mistaken for an AWS key id.
        assert_eq!(redact_stream_line("ASIA REGION"), "ASIA REGION");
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
            redact_stream_line(r#"  {"db": {"password": "EXAMPLE-NOT-A-SECRET"}}"#),
            r#"  {"db": {"password": "[redacted]"}}"#
        );
        assert_eq!(
            redact_stream_line(r#"{"api_key": "sekrit-canary", "host": "db.example"}"#),
            r#"{"api_key": "[redacted]", "host": "db.example"}"#
        );
        assert_eq!(
            redact_stream_line("  secret_token:  hunter2-canary"),
            "  secret_token:  [redacted]"
        );
        // The value-side rule still applies to the tokens a name did not claim.
        assert_eq!(
            redact_stream_line(r#"{"note": "fine", "count": 3}"#),
            r#"{"note": "fine", "count": 3}"#
        );
    }

    /// A JWT and a session cookie carry no provider prefix, so the value layer
    /// is blind to them. The header name is the only signal, and `curl -v`,
    /// an HTTP debug log, and a failing request dump all print it.
    #[test]
    fn credential_bearing_headers_drop_the_whole_line() {
        for line in [
            "> Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.canarypayloadvalue.sigcanary",
            "  authorization: Basic Y2FuYXJ5OnNlY3JldA==",
            "x-api-key: canary-api-key-value",
            "Proxy-Authorization: Bearer canary",
        ] {
            assert_eq!(
                redact_stream_line(line),
                "[redacted: line named a secret]",
                "{line} was not dropped"
            );
        }
        // The word alone is not a header, and dropping ordinary prose — or a
        // caller's test results — would make the stream useless.
        for line in [
            "authorization failed for user",
            "tests/test_auth.py::test_authorization: PASSED",
            "  x-api-keyring: rotated",
        ] {
            assert_eq!(redact_stream_line(line), line, "{line} was dropped");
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
            redact_stream_line("AuthError: token ghp_averyrealgithubtokenvalue rejected"),
            "AuthError: token [redacted: token] rejected"
        );
        assert_eq!(
            redact_stream_line("FAILED: tests/test_api.py::test_login"),
            "FAILED: tests/test_api.py::test_login"
        );
    }
}
