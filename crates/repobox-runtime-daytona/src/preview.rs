//! Preview URLs: private by default, signed per port, `--public` opt-in.
//!
//! Three kinds of URL reach a Daytona sandbox, and conflating any two of them
//! is a credential leak or a broken link:
//!
//! | Kind | Stable | Auth | Scope |
//! |---|---|---|---|
//! | standard host | yes | `x-daytona-preview-token` header, rotates per stop/start | **the whole sandbox** |
//! | standard host on a `--public` sandbox | yes | none | the whole sandbox |
//! | signed URL | no (opaque label) | in the URL, ≤ 24 h | **one port** |
//!
//! Measured against a live sandbox on 2026-09-20: the standard token is 32
//! characters and it authenticates the web terminal on `22222`, the toolbox
//! API on `2280` and the recordings dashboard on `33333`, so holding it is
//! holding a root shell. The signed token is 16 characters, travels inside the
//! hostname label rather than a header, and answers **401** on every port but
//! the one it was minted for.
//!
//! So this module hands out signed URLs and the standard *hostname*, and never
//! the standard token. The record keeps hosts only
//! ([`repobox_runtime_hosted::record::HostedRecord`] has no token field and
//! must never grow one), and a signed URL is treated as a secret for its TTL:
//! [`repobox_runtime_hosted::redact`] masks one by shape wherever a log line
//! could carry it.

use chrono::{DateTime, Utc};
use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_hosted::record::HostedRecord;

use crate::{DaytonaRuntime, sandbox_id_of, sidecar};

/// The TTL a `stack url` mints with when nothing asks for another.
///
/// Not the SDK's default, which is **60 seconds** — long enough to prove a
/// call worked and far too short for a person to open a link, read a page and
/// come back to it.
pub const DEFAULT_EXPIRES_SECONDS: u64 = 3_600;
/// The floor. Below a minute a URL expires between being printed and being
/// clicked, which reads as a broken sandbox rather than as an expired link.
pub const MIN_EXPIRES_SECONDS: u64 = 60;
/// Daytona's documented hard ceiling on a signed preview URL. This is the
/// control plane's number, not a taste: a larger request is refused upstream,
/// so refusing it here names the bound instead of surfacing a 400.
pub const MAX_EXPIRES_SECONDS: u64 = 86_400;

/// The header that suppresses the browser interstitial on a first load.
///
/// The warning page is shown to browser requests only, it sets a
/// `daytona-preview-page-accepted` cookie that lasts 24 hours once clicked
/// through, and `WebSocket` upgrades skip it entirely. `stack url --header`
/// prints the pair so a scripted `curl` does not have to discover it.
pub const SKIP_PREVIEW_WARNING_HEADER: &str = "X-Daytona-Skip-Preview-Warning";
pub const SKIP_PREVIEW_WARNING_VALUE: &str = "true";

/// One port's two URLs.
#[derive(Clone, Debug)]
pub struct Preview {
    pub port: u16,
    /// The standard, tokenless, stable hostname. Bare-fetchable only on a
    /// `--public` sandbox.
    pub host: String,
    /// The port-scoped signed URL. **A credential for its TTL.**
    pub signed_url: String,
    pub expires_at: DateTime<Utc>,
}

impl Preview {
    /// The URL to actually hand somebody, given the sandbox's posture.
    ///
    /// On a public sandbox the stable host is usable bare and is the better
    /// answer — it does not expire, and it is the value a bookmark should
    /// hold. On a private one only the signed URL opens.
    pub fn usable(&self, public: bool) -> &str {
        if public { &self.host } else { &self.signed_url }
    }
}

/// What one `preview` call minted, and the posture it observed.
#[derive(Clone, Debug)]
pub struct PreviewSet {
    pub previews: Vec<Preview>,
    /// Read off the sandbox rather than echoed from the launch flag: `public`
    /// is create-time and immutable, so the control plane's answer is the only
    /// one that can be true.
    pub public: bool,
    pub expires_in_seconds: u64,
}

impl PreviewSet {
    pub fn get(&self, port: u16) -> Option<&Preview> {
        self.previews.iter().find(|preview| preview.port == port)
    }

    /// The single expiry every URL in this set shares.
    ///
    /// On the envelope rather than per URL, because they were all minted in
    /// one call and cannot be handed out with independent lifetimes.
    pub fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.previews.first().map(|preview| preview.expires_at)
    }

    /// `"port"` while these are signed URLs, `"none"` on a public sandbox.
    ///
    /// Never `"sandbox"`: this build does not emit the sandbox-wide token on
    /// any surface, so there is no posture in which one is handed out.
    pub fn token_scope(&self) -> &'static str {
        if self.public { "none" } else { "port" }
    }
}

/// The header pair `--header` prints, and the `curl` spelling of it.
pub fn skip_warning_header() -> (&'static str, &'static str) {
    (SKIP_PREVIEW_WARNING_HEADER, SKIP_PREVIEW_WARNING_VALUE)
}

pub fn skip_warning_curl() -> String {
    format!("-H '{SKIP_PREVIEW_WARNING_HEADER}: {SKIP_PREVIEW_WARNING_VALUE}'")
}

/// Bound `--expires` before a single control-plane call is made.
///
/// Both ends are refused by name rather than clamped. A clamp would answer a
/// `--expires 7d` with a one-day link and no statement that it had done so,
/// and the operator would schedule around a lifetime the URL does not have.
pub fn validate_expires(seconds: u64) -> Result<u64> {
    if (MIN_EXPIRES_SECONDS..=MAX_EXPIRES_SECONDS).contains(&seconds) {
        return Ok(seconds);
    }
    Err(StackErrorCode::HostedPreviewUnavailable.error(format!(
        "`--expires {seconds}` is outside Daytona's bounds for a signed preview URL: it must be between {MIN_EXPIRES_SECONDS} and {MAX_EXPIRES_SECONDS} seconds ({} hours), which is the control plane's ceiling and not repobox's",
        MAX_EXPIRES_SECONDS / 3_600
    )))
}

impl DaytonaRuntime {
    /// Mint a signed URL per port and read back the standard hostnames.
    ///
    /// Nothing here is persisted. `stack url` re-fetches on every invocation
    /// precisely because the durable half — the hostname — is derivable and
    /// the ephemeral half is a credential.
    pub async fn preview_urls(
        &self,
        record: &HostedRecord,
        ports: &[u16],
        expires_seconds: u64,
    ) -> Result<PreviewSet> {
        let expires_seconds = validate_expires(expires_seconds)?;
        let Some(sandbox_id) = sandbox_id_of(record) else {
            return Err(StackErrorCode::HostedPreviewUnavailable.error(format!(
                "the launch record for `{}` names no sandbox, so there is nothing to publish a preview URL for",
                record.sandbox_name
            )));
        };
        if ports.is_empty() {
            return Err(StackErrorCode::HostedPreviewUnavailable.error(format!(
                "the launch record for `{}` published no ports, so there is nothing to sign",
                record.sandbox_name
            )));
        }
        let response = self
            .invoke(
                "preview",
                &serde_json::json!({
                    "sandbox_id": sandbox_id,
                    "ports": ports,
                    "expires_s": expires_seconds,
                }),
            )
            .await?;
        let data = sidecar::payload(&response);
        let public = data
            .get("public")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(record.public);
        let rows = data
            .get("previews")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if rows.is_empty() {
            // The sidecar answers with an empty list rather than an error for a
            // sandbox that is not running, so the phase it observed can be
            // named here instead of guessed at.
            let phase = data
                .get("repobox_state")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("an unrecognised state");
            return Err(StackErrorCode::HostedPreviewUnavailable.error(format!(
                "Daytona sandbox `{}` is {phase}, so no preview URL was signed; signing a port on a sandbox that is not serving produces a link that fails in a browser with no diagnosis",
                record.sandbox_name
            )));
        }
        let previews = rows.iter().filter_map(read_preview).collect::<Vec<_>>();
        if previews.len() != rows.len() {
            return Err(StackErrorCode::HostedSidecarFailed.error(format!(
                "the Daytona sidecar returned {} preview rows and only {} of them carried a port, an https host and an https signed URL",
                rows.len(),
                previews.len()
            )));
        }
        Ok(PreviewSet {
            previews,
            public,
            expires_in_seconds: expires_seconds,
        })
    }
}

/// One `previews[]` row, or `None` when it is not one.
///
/// Both URLs are gated on `https://`: the proxy is https-only, and a plaintext
/// value here would be a redirect somebody else controls.
fn read_preview(row: &serde_json::Value) -> Option<Preview> {
    let port = u16::try_from(row.get("port")?.as_u64()?).ok()?;
    let host = https_origin(row.get("host")?.as_str()?)?;
    let signed_url = https_origin(row.get("signed_url")?.as_str()?)?;
    let expires_at = row
        .get("expires_at")
        .and_then(serde_json::Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|parsed| parsed.with_timezone(&Utc))?;
    Some(Preview {
        port,
        host,
        signed_url,
        expires_at,
    })
}

fn https_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let cleaned = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    cleaned
        .starts_with("https://")
        .then(|| cleaned.trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_is_refused_at_both_ends_and_never_clamped() {
        assert_eq!(validate_expires(DEFAULT_EXPIRES_SECONDS).unwrap(), 3_600);
        assert_eq!(validate_expires(MIN_EXPIRES_SECONDS).unwrap(), 60);
        assert_eq!(validate_expires(MAX_EXPIRES_SECONDS).unwrap(), 86_400);
        for refused in [0, 59, MAX_EXPIRES_SECONDS + 1, 604_800] {
            let error = validate_expires(refused).expect_err("out of bounds");
            assert_eq!(error.code, "hosted_preview_unavailable");
            assert!(
                error.message.contains("86400"),
                "the refusal must name the ceiling: {}",
                error.message
            );
        }
    }

    #[test]
    fn a_preview_row_needs_a_port_two_https_urls_and_an_expiry() {
        let row = serde_json::json!({
            "port": 8080,
            "host": "https://8080-sb.daytonaproxy01.net",
            "signed_url": "https://8080-abcdefgh12345678.daytonaproxy01.net",
            "expires_at": "2026-09-20T18:41:00Z",
        });
        let preview = read_preview(&row).expect("a complete row");
        assert_eq!(preview.port, 8080);
        assert_eq!(preview.host, "https://8080-sb.daytonaproxy01.net");

        let mut plaintext = row.clone();
        plaintext["signed_url"] = serde_json::json!("http://8080-abcdefgh12345678.example.net");
        assert!(read_preview(&plaintext).is_none(), "http is refused");

        let mut undated = row.clone();
        undated["expires_at"] = serde_json::Value::Null;
        assert!(
            read_preview(&undated).is_none(),
            "an undated URL is refused"
        );
    }

    #[test]
    fn a_public_sandbox_hands_out_the_stable_host_and_reports_no_token_scope() {
        let preview = Preview {
            port: 8080,
            host: "https://8080-sb.daytonaproxy01.net".to_owned(),
            signed_url: "https://8080-abcdefgh12345678.daytonaproxy01.net".to_owned(),
            expires_at: Utc::now(),
        };
        assert_eq!(preview.usable(true), preview.host);
        assert_eq!(preview.usable(false), preview.signed_url);

        let private = PreviewSet {
            previews: vec![preview.clone()],
            public: false,
            expires_in_seconds: DEFAULT_EXPIRES_SECONDS,
        };
        assert_eq!(private.token_scope(), "port");
        let public = PreviewSet {
            previews: vec![preview],
            public: true,
            expires_in_seconds: DEFAULT_EXPIRES_SECONDS,
        };
        assert_eq!(public.token_scope(), "none");
        // `"sandbox"` is deliberately unreachable: no surface in this build
        // emits the sandbox-wide token, which is shell access.
        for set in [&private, &public] {
            assert_ne!(set.token_scope(), "sandbox");
        }
    }

    #[test]
    fn the_skip_warning_header_is_spelled_once() {
        let (name, value) = skip_warning_header();
        assert_eq!(name, "X-Daytona-Skip-Preview-Warning");
        assert_eq!(value, "true");
        assert_eq!(
            skip_warning_curl(),
            "-H 'X-Daytona-Skip-Preview-Warning: true'"
        );
    }
}
