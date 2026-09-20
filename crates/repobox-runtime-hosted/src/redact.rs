//! The two-layer secret redactor every hosted surface goes through.
//!
//! ADR 0001 A8 merged two redactors into one because "writing a second one for
//! a second surface is how the weaker of the two ends up on the surface that
//! leaks". A second *crate* is the same failure with more distance, so this
//! module is shared by every hosted provider rather than copied into each.

use crate::secrets::{SECRET_ALLOWLIST, SECRET_FILE_ENV};
use crate::supervisor::SUPERVISOR_GENERATED_NAMES;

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
/// Bounds on the sidecar stderr tail surfaced in an error envelope.
pub const STDERR_TAIL_LINES: usize = 12;
pub const STDERR_TAIL_LINE_CHARS: usize = 200;
pub const STDERR_TAIL_CHARS: usize = 1_200;
/// What a whole line becomes when it names a secret. One constant so the tail,
/// the log stream, and a command's own output cannot disagree about it.
pub const REDACTED_LINE: &str = "[redacted: line named a secret]";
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
pub const STREAM_LINE_MAX_CHARS: usize = 8_000;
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
/// and secret-store credentials, the post-allowlist secret tempfile, and the
/// two halves of the R2 dump credential.
///
/// The R2 pair earns the strongest layer: the token is **bucket**-scoped, so it
/// reaches every other tenant of a shared bucket, and `REPOBOX_R2_ACCESS_KEY_ID`
/// is invisible to [`name_is_secret_ish`] — it ends in `_ID`, not `_KEY`.
const DENIED_NAME_MARKERS: [&str; 8] = [
    "MODAL_TOKEN",
    "INFISICAL_",
    "XATA_",
    "RAILWAY_",
    "dev_login",
    "REPOBOX_R2_ACCESS_KEY_ID",
    "REPOBOX_R2_SECRET_ACCESS_KEY",
    SECRET_FILE_ENV,
];

/// URL schemes and hosts that carry a credential in the string itself.
const CREDENTIAL_URL_MARKERS: [&str; 4] = ["postgres://", "postgresql://", "mysql://", "xata.sh"];
pub fn redact_sidecar_stderr(raw: &str) -> String {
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
pub fn redact_log_line(line: &str) -> String {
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
pub fn redact_streamed_log_line(line: &str) -> String {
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
pub fn redact_secret_values(text: &str) -> String {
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
    if is_signed_preview_url(bare) {
        return wrap("[redacted: signed preview url]");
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

/// A Daytona **signed** preview URL, whose credential is the hostname itself.
///
/// The shape is `https://{port}-{token}.<proxy-domain>/…`, measured live on
/// 2026-09-20: `https://6080-keqlywzv2o75uzyl.daytonaproxy01.net/vnc.html`.
/// The token is a 16-character lowercase-alphanumeric run, it is bound to that
/// one port, and until it expires anybody holding the string can open the
/// service behind it. So a log line carrying one is a leaked credential with a
/// TTL, and masking it is the same rule `X-Amz-Signature` gets — it just lives
/// in a different part of the URL. The task brief expected a query parameter;
/// the live API puts it in the host label instead, so that is what this reads.
///
/// The **standard** hostname is deliberately *not* masked. It has the same
/// `{port}-{something}.<proxy-domain>` shape but `something` is the sandbox
/// id, a 36-character UUID carrying four hyphens, and it authenticates
/// nothing at all on a private sandbox — masking it would delete the one
/// stable identifier `stack status`, the record and every diagnostic print.
/// The discriminator is therefore the label's own alphabet and length, not the
/// domain: hyphens mean sandbox id, no hyphens means token.
fn is_signed_preview_url(bare: &str) -> bool {
    /// Daytona's signed tokens are 16 characters. The window is wider than the
    /// measured value on purpose — a control plane that lengthens its token
    /// must not silently stop being redacted — and stops well short of the
    /// 36-character hyphenated sandbox id.
    const TOKEN_MIN_CHARS: usize = 12;
    const TOKEN_MAX_CHARS: usize = 32;
    let Some(rest) = bare
        .strip_prefix("https://")
        .or_else(|| bare.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let Some((label, domain)) = authority.split_once('.') else {
        return false;
    };
    // The proxy domain is the control plane's to choose and is discovered at
    // runtime, so this matches the vendor rather than one hostname.
    if !domain.to_ascii_lowercase().contains("daytona") {
        return false;
    }
    let Some((port, token)) = label.split_once('-') else {
        return false;
    };
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && (TOKEN_MIN_CHARS..=TOKEN_MAX_CHARS).contains(&token.len())
        && token.bytes().all(|byte| byte.is_ascii_alphanumeric())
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
            "ACCESS_KEY",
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

pub(crate) fn with_stderr_tail(detail: String, stderr: &str) -> String {
    let tail = redact_sidecar_stderr(stderr);
    if tail.is_empty() {
        detail
    } else {
        format!("{detail}; sidecar stderr (redacted): {tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Daytona signed preview URL is a credential for its TTL, so it must not
    /// survive a log line — and the standard hostname, which authenticates
    /// nothing, must survive every one.
    ///
    /// Both have the shape `{port}-{label}.<proxy-domain>`. The discriminator
    /// is the label: a 36-character hyphenated sandbox id, or an unhyphenated
    /// token. Getting that backwards either leaks a live URL or deletes the one
    /// stable identifier every hosted diagnostic prints.
    #[test]
    fn a_signed_preview_url_is_masked_and_the_standard_hostname_is_not() {
        let signed = "https://6080-keqlywzv2o75uzyl.daytonaproxy01.net/vnc.html?autoconnect=1";
        let redacted = redact_log_line(&format!("opening {signed}"));
        assert!(
            !redacted.contains("keqlywzv2o75uzyl"),
            "the signed token survived: {redacted}"
        );
        assert!(redacted.contains("[redacted: signed preview url]"));

        let standard = "https://8080-8f015889-deae-4ddf-b6b1-cac8150e89c1.daytonaproxy01.net/";
        assert_eq!(
            redact_log_line(&format!("gateway {standard}")),
            format!("gateway {standard}"),
            "the tokenless standard hostname must never be masked"
        );

        // Neither a non-Daytona host nor a bare word of the same length is
        // touched: this rule is about one vendor's URL shape, not about every
        // sixteen-character string.
        let elsewhere = "https://6080-keqlywzv2o75uzyl.example.net/vnc.html";
        assert!(redact_log_line(elsewhere).contains("keqlywzv2o75uzyl"));
    }

    /// The same rule has to fire on the three surfaces a signed URL can reach:
    /// the streamed log line, the sidecar's stderr tail, and a nested
    /// diagnostic string.
    #[test]
    fn every_surface_that_can_carry_a_signed_preview_url_masks_it() {
        let line = "minio https://9000-3hdfostmq8cibpmp.daytonaproxy01.net/bucket";
        for masked in [
            redact_streamed_log_line(line),
            redact_secret_values(line),
            redact_sidecar_stderr(line),
        ] {
            assert!(
                !masked.contains("3hdfostmq8cibpmp"),
                "a signed preview token leaked: {masked}"
            );
        }
    }

    /// The 32-character sandbox-wide preview token is shell access, and it is
    /// bare — no name next to it, no provider prefix. The entropy rule is what
    /// catches it, and this pins that it does.
    #[test]
    fn the_sandbox_wide_preview_token_is_masked_by_entropy_alone() {
        let masked = redact_log_line("x-daytona-preview-token is ab12cd34ef56gh78ij90kl12mn34op56");
        assert!(
            !masked.contains("ab12cd34ef56gh78ij90kl12mn34op56"),
            "the sandbox-wide token survived: {masked}"
        );
    }
}
