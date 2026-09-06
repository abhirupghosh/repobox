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
/// What a whole line becomes when it names a secret. One constant so the tail,
/// the log stream, and a command's own output cannot disagree about it.
const REDACTED_LINE: &str = "[redacted: line named a secret]";
/// What a value introduced by a credential *header* becomes. Distinct from
/// `[redacted: token]` so a reader can tell "this was masked because of the
/// word before it" from "this was masked because of its own shape".
const REDACTED_CREDENTIAL: &str = "[redacted: credential]";
/// What a bare, high-entropy value becomes. Named separately because it is the
/// only mask that fires on entropy alone, and a reader deserves to know that a
/// checksum-shaped token may have been caught by it.
const REDACTED_ENTROPY: &str = "[redacted: high-entropy value]";
/// Bound on one line leaving a sandbox, whether it came from `stack logs` or
/// from a command's own output under `stack exec`.
///
/// One number for both, because both go through one redactor: a log line and a
/// `pytest` line are the same kind of thing to everything downstream, and two
/// caps would be two contract sentences that can drift apart. Wide enough for a
/// real traceback frame or a JSON access-log record, narrow enough that a
/// runaway line cannot blow up an agent's stream buffer.
const STREAM_LINE_MAX_CHARS: usize = 8_000;
/// How much of a streaming verb's stderr is retained for an error envelope.
/// The tail is bounded again by [`redact_sidecar_stderr`]; this only stops an
/// unbounded read.
const STREAMED_STDERR_CAPTURE_BYTES: u64 = 64 * 1024;
/// Bound on one raw stdout line read from the sidecar, in bytes.
///
/// The sidecar bounds each line it emits to `SIDECAR_STREAM_LINE_CHARS`
/// characters; this is that line's JSON encoding with room for every character
/// to have escaped, so the sandbox's own bound binds first and this one only
/// catches a sidecar that ignored it. Both exist: a bound only on what is
/// *emitted* leaves the host buffering whatever arrives, which is why this one
/// guards every streaming verb rather than only the one whose sidecar caps.
const SIDECAR_LINE_BYTES: usize = 256 * 1024;
/// The sidecar's per-line character bound (`modal_sidecar.py`
/// `STREAM_LINE_CHARS`). Wider than [`STREAM_LINE_MAX_CHARS`] on purpose: the
/// host classifies a whole line for secrets before truncating it for display,
/// so the window the classifier sees has to be wider than the display bound.
const SIDECAR_STREAM_LINE_CHARS: usize = 20_000;
/// The classifier's window must be wider than the display bound, or
/// [`redact_streamed_log_line`] never sees a secret name the display bound cut
/// off.
const _: () = assert!(SIDECAR_STREAM_LINE_CHARS > STREAM_LINE_MAX_CHARS);
/// A conforming sidecar's longest line must fit inside the raw byte cap even
/// when every one of its characters escapes to `\uXXXX`, or a legitimate line
/// gets cut and stops parsing as JSON.
const _: () = assert!(SIDECAR_LINE_BYTES > SIDECAR_STREAM_LINE_CHARS * 6 + 1_024);
/// Provider token prefixes that identify a credential by shape, not by name.
/// Modal (`ak-`/`as-`), GitHub, OpenAI-style (`sk-`), Stripe/WorkOS-style
/// (`sk_`/`rk_`), npm, AWS access-key ids, `GitLab`, Slack, `DigitalOcean`, and
/// `eyJ` — the base64url of `{"`, which is how every JWT header starts.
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
    "eyJ",
];
/// Receives one already-redacted line of remote output as it arrives.
///
/// Deliberately infallible: a caller whose own write fails records that itself
/// and keeps draining, because abandoning the pipe mid-verb would leave the
/// sidecar — and the remote command behind it — running unattended.
pub type StreamSink<'a> = &'a mut (dyn FnMut(&str, &str) + Send);

/// Minimum length of a bare alphanumeric run treated as a credential by
/// entropy alone. The launcher's own generated values are the floor this has to
/// clear: `MINIO_ROOT_PASSWORD` and `DEV_LOGIN_SECRET` are `random_token(24)`,
/// i.e. 48 hex characters.
const HIGH_ENTROPY_MIN_CHARS: usize = 32;

/// Punctuation stripped from both ends of a token before it is classified, and
/// put back afterwards: `(PEPPER_API_URL=…)` must not lose its parenthesis just
/// because the value inside it was masked.
///
/// JSON and array delimiters are in the set because a command's own output is
/// as likely to be a config dump or an API response as an env pair, and
/// `{"password":` has to reach the classifier as the same shape `password=`
/// does.
const TOKEN_TRIM: [char; 11] = ['"', '\'', '(', ')', ',', ';', '`', '{', '}', '[', ']'];

/// Header and banner names whose credential is the **next** whitespace-separated
/// token rather than part of the same one.
///
/// A closed list rather than [`name_is_secret_ish`]: this rule masks a token
/// purely because of the word before it, so a loose match here would eat the
/// word after every ordinary `[supervisor] session: starting` diagnostic — and,
/// on a command's own output, the `PASSED` after `test_authorization:`. These
/// are the shapes that actually appear in the surfaces repobox streams — HTTP
/// request/response headers in `nginx-access.log` and `nginx.log`, the `MinIO`
/// startup banner in `minio.log`, and the JSON an exec'd command prints.
///
/// Stored with `-` and `_` already removed, and matched against a name
/// normalized the same way: `X-Api-Key:` on the wire, `api_key` in a JSON dump
/// and `apikey` in a banner are one name, and listing all three spellings of
/// each is how one of them gets forgotten. Normalizing does not loosen the
/// match — it is still equality, so `test_authorization` (`testauthorization`)
/// still does not introduce anything.
const CREDENTIAL_INTRODUCERS: [&str; 13] = [
    "accesskey",
    "apikey",
    "authorization",
    "cookie",
    "passwd",
    "password",
    "proxyauthorization",
    "rootpass",
    "rootuser",
    "secretkey",
    "setcookie",
    "xapikey",
    "xauthtoken",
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
    invoke_uncorrected(verb, request, secret_file, deadline)
        .await
        .map_err(|error| retarget_suggestion(error, verb))
}

async fn invoke_uncorrected(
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
///
/// Two overrides, two concerns, and they compose rather than compete: the
/// shared `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` bounds how long *this host*
/// waits on a sidecar process, while `exec` derives its host deadline from the
/// budget the **remote** command carries ([`exec_remote_timeout_seconds`]) so
/// the remote side always times out first. [`status_liveness_deadline`] is the
/// third case: a read surface takes the *minimum* of the control deadline and
/// its own ceiling, so an operator can tighten it but never unbound it.
pub(crate) fn sidecar_deadline(verb: &str) -> Duration {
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

/// The environment variable that actually governs `verb`'s deadline.
///
/// Named in the timeout message rather than assuming the shared one: `exec` has
/// its own budget, and pointing a caller at `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`
/// would have them raise the *launch* budget to make a test suite fit.
fn timeout_override_env(verb: &str) -> &'static str {
    if verb == "exec" {
        EXEC_TIMEOUT_ENV
    } else {
        SIDECAR_TIMEOUT_ENV
    }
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
/// Hosted `stack logs` and hosted `stack exec` both send every streamed line
/// through this rather than growing a second redactor. The sandbox's
/// `supervisor.log` is the certified entrypoint's own stdout, which prints
/// environment composition, `psql` invocations and `MinIO` startup banners; a
/// command's own output is a config dump, an API response, or a failing
/// assertion diff. Both are exactly the surface a second, weaker implementation
/// would leak from, and the two lanes that built them each found shapes the
/// other had not — so there is one implementation carrying both sets.
///
/// What this is **not**: a literal-value redactor. It never sees the launch's
/// resolved bundle, so it recognizes credentials by name-adjacency and by
/// shape, not by comparing against the values that were injected. That is not
/// an oversight on the exec path either: materializing the host's bundle to
/// build a value-based redactor would re-create the exact defect the hosted
/// audit found, a `stack exec` carrying the full preprod bundle.
///
/// So it is **best-effort by shape**, with one stated cost: a bare value that
/// no rule recognizes — an AWS *secret* access key, a `SESSION_COOKIE_PASSWORD`
/// whose name is not next to it, a PEM body — survives. ADR 0001 §17 records
/// the deviation, and the agent contract tells agents the consequence: do not
/// `exec` a command whose job is to print a secret value.
pub(crate) fn redact_log_line(line: &str) -> String {
    if line_names_a_secret(line) {
        return REDACTED_LINE.to_owned();
    }
    redact_secret_values(line)
}

/// One line leaving a sandbox, redacted and then capped, ready for the wire.
///
/// Used by `stack logs` and by `stack exec` alike: the cap is the same number
/// for both, and it is applied to the *redacted* text. Classifying and masking
/// the whole line before bounding it is load-bearing — truncating first
/// disabled the drop-whole layer for exactly the lines that most needed it, a
/// config dump whose value appears early and whose `DATABASE_URL` appears past
/// the bound, which kept the value and lost the name that would have dropped it.
pub(crate) fn redact_streamed_log_line(line: &str) -> String {
    truncate_chars(&redact_log_line(line), STREAM_LINE_MAX_CHARS)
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
            output.push_str(&mask_introduced_value(token));
            expecting_credential = false;
            continue;
        }
        output.push_str(&redact_secret_token(token));
        expecting_credential = token_introduces_a_credential(token);
    }
    output
}

/// Mask a value the previous token introduced, keeping the structural
/// punctuation around it so the surrounding JSON still reads.
///
/// A command's own output is as likely to be a config dump as a header line,
/// and `"password": "hunter2",` has to come back as `"password": "…",` rather
/// than losing the quote and the comma that make the rest of the object parse.
fn mask_introduced_value(token: &str) -> String {
    let lead = token.len() - token.trim_start_matches(TOKEN_TRIM).len();
    let trail = token.len() - token.trim_end_matches(TOKEN_TRIM).len();
    if lead + trail >= token.len() {
        // Punctuation only: `"password": {` has no value to mask here.
        return token.to_owned();
    }
    format!(
        "{}{REDACTED_CREDENTIAL}{}",
        &token[..lead],
        &token[token.len() - trail..]
    )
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
///
/// The name is trimmed again *after* the separator comes off, because JSON
/// writes the same thing as `"password":` — one token whose punctuation sits on
/// both sides of the quote the separator hides.
fn token_introduces_a_credential(token: &str) -> bool {
    let bare = token.trim_matches(TOKEN_TRIM);
    if is_auth_scheme(bare) {
        return true;
    }
    let Some(name) = bare.strip_suffix([':', '=']) else {
        return false;
    };
    let name = name
        .trim_matches(TOKEN_TRIM)
        .chars()
        .filter(|character| *character != '-' && *character != '_')
        .flat_map(char::to_lowercase)
        .collect::<String>();
    CREDENTIAL_INTRODUCERS.contains(&name.as_str())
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

/// Read one `\n`-terminated line into `line`, keeping at most `limit` bytes.
///
/// `tokio::io::Lines::next_line` grows a `String` with no cap, so one remote
/// line — `stack exec -- cat dist/bundle.js` on a minified artifact — became
/// one unbounded host allocation, and [`redact_streamed_log_line`]'s character
/// bound only applied once that line, its `serde_json::Value`, and an owned
/// copy were already resident. Worst for `exec`, where the output is
/// caller-controlled and the budget is an hour, but `logs` reads the same
/// remote-controlled bytes, so both streaming verbs read through this.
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
            "the Modal sidecar did not finish `{verb}` within {}s and its process group was killed; set `{}` to allow longer",
            deadline.as_secs(),
            timeout_override_env(verb)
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
    // "The control plane answered, and there is no such sandbox" is a different
    // fact from "the control plane could not be asked", and the TTL reap
    // deletes a record on the first and keeps it on the second.
    if response.get("kind").and_then(serde_json::Value::as_str) == Some("sandbox_absent") {
        return Err(StackErrorCode::HostedSandboxAbsent.error(with_stderr_tail(detail, &stderr)));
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
/// One streaming engine for both streaming verbs. `logs` and `exec` differ in
/// what their events *mean* — a log line versus a command's output line plus a
/// final `result` — but not in how the bytes are read, bounded, cancelled, or
/// turned into a catalog failure, and two implementations of that would be two
/// cancel semantics and two line bounds waiting to drift.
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
    invoke_streaming_uncorrected(
        verb,
        request,
        keep_stdin_open,
        deadline,
        interrupt,
        on_event,
    )
    .await
    .map_err(|error| retarget_suggestion(error, verb))
}

async fn invoke_streaming_uncorrected<F, C>(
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
            "the Modal sidecar did not finish `{verb}` within {}s and its process group was killed; set `{}` to allow longer",
            deadline.map_or(0, |deadline| deadline.as_secs()),
            timeout_override_env(verb)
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
    let Some(stdout) = stdout else {
        return Err(StackErrorCode::HostedSdkUnavailable
            .error(format!("the Modal sidecar produced no stdout for `{verb}`")));
    };
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut raw = Vec::new();
    while let Some(truncated) = read_capped_line(&mut reader, SIDECAR_LINE_BYTES, &mut raw).await? {
        if truncated {
            // A cut line is not JSON any more. Saying so on the stream is the
            // honest answer: silently dropping it would either lose a line the
            // caller asked for or let a fragment masquerade as the structured
            // response, which is how a lost line becomes a reported success.
            progress.events.set(progress.events.get().saturating_add(1));
            on_event(&serde_json::json!({
                "ok": true,
                "verb": verb,
                "event": "line",
                "stream": "stderr",
                "line": "[sidecar: one line exceeded the host's line bound and was dropped]",
            }))?;
            continue;
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        // Non-JSON noise on stdout is ignored rather than fatal: it proves the
        // script ran, and a warning printed by `uv` must not end a follow.
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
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
    if failure.get("kind").and_then(serde_json::Value::as_str) == Some("sandbox_absent") {
        return StackErrorCode::HostedSandboxAbsent.error(with_stderr_tail(detail, stderr));
    }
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
            command.env("PYTHONPATH", directory.path());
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
            command.env("PYTHONPATH", directory.path());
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

    /// The golden-dogfood gate's in-sandbox authed lane reports whether the
    /// sign-in populated its cookie jar, and it reads that answer back out of
    /// this redactor's output. Any name carrying `SESSION` or `COOKIE` is
    /// dropped by [`name_is_secret_ish`], so the obvious spellings make the
    /// gate unable to observe its own success: `cookie=yes` and
    /// `session_cookie_present=yes` both come back `[redacted]`, and
    /// `authed_session_cookie` then fails a sign-in that worked.
    ///
    /// This test is here, in the crate that owns the rule, because the gate's
    /// own fixtures exercise the gate's mirror of these rules rather than this
    /// function. If a future rule swallows the marker, this fails rather than
    /// the next hosted run.
    #[test]
    fn the_golden_dogfood_authed_marker_survives_redaction() {
        // The whole assertion line, as the gate's in-sandbox lane emits it: the
        // gate parses every field back out of this, so any one of them being
        // masked makes a sub-check unable to observe its own result.
        let line = "AUTHED login=200 login_port=3517 signin_header=sent \
signed_in_jar=neura-sandbox-session data=200 source=pepper";
        assert_eq!(
            redact_streamed_log_line(line),
            line,
            "scripts/golden-dogfood.sh parses signin_header and signed_in_jar out of this line"
        );
        // Each of these is a spelling that was tried and had to be abandoned.
        // `name_is_secret_ish` matches on a name *containing* the marker, so
        // the obvious words all lose: COOKIE and SESSION mask the value, and
        // DEV_LOGIN drops the entire line.
        for swallowed in [
            "AUTHED login=200 cookie=yes data=200 source=pepper",
            "AUTHED login=200 session_cookie_present=yes data=200 source=pepper",
            "AUTHED login=200 secret_header=sent data=200 source=pepper",
            "AUTHED login=200 dev_login_header=sent data=200 source=pepper",
        ] {
            assert_ne!(
                redact_streamed_log_line(swallowed),
                swallowed,
                "a name carrying COOKIE, SESSION, SECRET or DEV_LOGIN is expected to be redacted: {swallowed}"
            );
        }
    }
}
