// P1B-4 builds the isolated materialization layer. P1B-7 wires it into stack execution.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;

use repobox_core::redaction::SecretRedactor;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};
use serde::Serialize;
use tokio::process::Command;

const INFISICAL_SOURCE: &str = "Infisical";
const RAILWAY_SOURCE: &str = "Railway";

pub const API_BUNDLE_PATH: &str = "/api";
pub const FRONTEND_BUNDLE_PATH: &str = "/frontend";
pub const TOOLING_BUNDLE_PATH: &str = "/repobox";

pub trait SecretBundleSource {
    async fn fetch(&self, environment: &str, path: &str) -> Result<BTreeMap<String, String>>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct InfisicalSource;

impl SecretBundleSource for InfisicalSource {
    async fn fetch(&self, environment: &str, path: &str) -> Result<BTreeMap<String, String>> {
        let (mut command, passthrough_names) = isolated_infisical_command();
        let output = command
            .arg("run")
            .arg(format!("--env={environment}"))
            .arg(format!("--path={path}"))
            .args(["--", "env", "-0"])
            .output()
            .await
            .map_err(|error| source_unavailable(INFISICAL_SOURCE, &error))?;

        ensure_source_succeeded(INFISICAL_SOURCE, output.status, &output.stderr)?;
        let mut variables = parse_nul_environment(&output.stdout)?;
        variables.retain(|name, _| !passthrough_names.contains(name));
        Ok(variables)
    }
}

#[derive(Clone, Debug)]
pub struct RailwaySource {
    service: String,
}

impl RailwaySource {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

impl SecretBundleSource for RailwaySource {
    async fn fetch(&self, environment: &str, _path: &str) -> Result<BTreeMap<String, String>> {
        let output = Command::new("railway")
            .args([
                "variables",
                "-s",
                &self.service,
                "-e",
                environment,
                "--json",
            ])
            .output()
            .await
            .map_err(|error| source_unavailable(RAILWAY_SOURCE, &error))?;

        ensure_source_succeeded(RAILWAY_SOURCE, output.status, &output.stderr)?;
        parse_railway_json(&output.stdout)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SecretBundleSummary {
    pub variable_count: usize,
    pub variable_names: Vec<String>,
}

pub async fn materialize_bundle<S: SecretBundleSource>(
    source: &S,
    environment: &str,
    path: &str,
) -> Result<(BTreeMap<String, String>, SecretRedactor)> {
    let variables = source.fetch(environment, path).await?;
    let mut redactor = SecretRedactor::default();
    for value in variables.values() {
        redactor.add(value);
    }
    Ok((variables, redactor))
}

pub fn dry_run_summary(variables: &BTreeMap<String, String>) -> SecretBundleSummary {
    SecretBundleSummary {
        variable_count: variables.len(),
        variable_names: variables.keys().cloned().collect(),
    }
}

fn parse_nul_environment(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut variables = BTreeMap::new();
    for entry in bytes
        .split(|byte| *byte == b'\0')
        .filter(|entry| !entry.is_empty())
    {
        let Some(separator) = entry.iter().position(|byte| *byte == b'=') else {
            return Err(bundle_failed(
                INFISICAL_SOURCE,
                "returned a malformed environment entry",
            ));
        };
        let name = std::str::from_utf8(&entry[..separator])
            .map_err(|_| bundle_failed(INFISICAL_SOURCE, "returned a non-UTF-8 variable name"))?;
        if name.is_empty() {
            return Err(bundle_failed(
                INFISICAL_SOURCE,
                "returned an empty variable name",
            ));
        }
        let value = std::str::from_utf8(&entry[separator + 1..])
            .map_err(|_| bundle_failed(INFISICAL_SOURCE, "returned a non-UTF-8 variable value"))?;
        variables.insert(name.to_owned(), value.to_owned());
    }
    Ok(variables)
}

fn parse_railway_json(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    serde_json::from_slice(bytes)
        .map_err(|_| bundle_failed(RAILWAY_SOURCE, "returned an invalid variables JSON object"))
}

fn isolated_infisical_command() -> (Command, BTreeSet<String>) {
    let mut command = Command::new("infisical");
    command.env_clear();

    let passthrough = std::env::vars_os()
        .filter(|(name, _)| infisical_needs_environment(name))
        .collect::<Vec<_>>();
    let names = passthrough
        .iter()
        .filter_map(|(name, _)| name.to_str().map(str::to_owned))
        .collect();
    command.envs(passthrough);
    (command, names)
}

fn infisical_needs_environment(name: &OsStr) -> bool {
    const RUNTIME_NAMES: &[&str] = &[
        "PATH",
        "HOME",
        "USERPROFILE",
        "XDG_CONFIG_HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SYSTEMROOT",
        "PATHEXT",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ];
    name.to_str()
        .is_some_and(|name| name.starts_with("INFISICAL_") || RUNTIME_NAMES.contains(&name))
}

fn ensure_source_succeeded(
    source: &str,
    status: std::process::ExitStatus,
    stderr: &[u8],
) -> Result<()> {
    if status.success() {
        return Ok(());
    }

    // Captured stderr may itself contain credentials. It is inspected in memory only to
    // classify authentication failures, passed through the redactor, and never emitted.
    let stderr = String::from_utf8_lossy(stderr);
    let normalized = stderr.to_ascii_lowercase();
    let unauthorized = status.code() == Some(4)
        || [
            "unauthorized",
            "not authenticated",
            "authentication failed",
            "forbidden",
            "access denied",
            "invalid token",
            "not logged in",
            "status 401",
            "status 403",
        ]
        .iter()
        .any(|marker| normalized.contains(marker));
    let _redacted_stderr = redact_captured_stderr(&stderr);

    let code = if unauthorized {
        StackErrorCode::SecretSourceUnauthorized
    } else {
        StackErrorCode::SecretBundleFailed
    };
    Err(code.error(format!(
        "{source} could not materialize the requested secret bundle"
    )))
}

fn redact_captured_stderr(stderr: &str) -> String {
    let mut redactor = SecretRedactor::default();
    // Source diagnostics are untrusted and can echo arbitrary credential material. Until a
    // bundle has been returned there is no smaller safe set of known values, so redact the
    // captured diagnostic as a whole rather than risking a partial leak.
    redactor.add(stderr);
    redactor.redact(stderr)
}

fn source_unavailable(source: &str, error: &io::Error) -> RepoboxError {
    let message = if error.kind() == io::ErrorKind::NotFound {
        format!("{source} is not installed or is unavailable")
    } else {
        format!("{source} could not be started")
    };
    StackErrorCode::SecretSourceUnavailable.error(message)
}

fn bundle_failed(source: &str, message: &str) -> RepoboxError {
    StackErrorCode::SecretBundleFailed.error(format!("{source} {message}"))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    struct FakeSource {
        variables: BTreeMap<String, String>,
    }

    impl SecretBundleSource for FakeSource {
        async fn fetch(&self, _environment: &str, _path: &str) -> Result<BTreeMap<String, String>> {
            Ok(self.variables.clone())
        }
    }

    #[test]
    fn nul_environment_parser_preserves_equals_and_empty_values() {
        let parsed = parse_nul_environment(b"ALPHA=one\0EMPTY=\0TOKEN=part=two\0").unwrap();
        assert_eq!(parsed.get("ALPHA").map(String::as_str), Some("one"));
        assert_eq!(parsed.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(parsed.get("TOKEN").map(String::as_str), Some("part=two"));
    }

    #[test]
    fn railway_json_parser_accepts_string_variables() {
        let parsed = parse_railway_json(br#"{"ALPHA":"one","TOKEN":"part=two"}"#).unwrap();
        assert_eq!(parsed.get("ALPHA").map(String::as_str), Some("one"));
        assert_eq!(parsed.get("TOKEN").map(String::as_str), Some("part=two"));
    }

    #[test]
    fn bundle_paths_match_the_provisioned_contract() {
        assert_eq!(API_BUNDLE_PATH, "/api");
        assert_eq!(FRONTEND_BUNDLE_PATH, "/frontend");
        assert_eq!(TOOLING_BUNDLE_PATH, "/repobox");
    }

    #[test]
    fn infisical_subprocess_inherits_only_runtime_and_auth_environment() {
        assert!(infisical_needs_environment(&OsString::from("PATH")));
        assert!(infisical_needs_environment(&OsString::from(
            "INFISICAL_CLIENT_SECRET"
        )));
        assert!(!infisical_needs_environment(&OsString::from("GH_TOKEN")));
        assert!(!infisical_needs_environment(&OsString::from(
            "UNRELATED_DATABASE_URL"
        )));
    }

    #[tokio::test]
    async fn bundle_values_are_redacted_in_diagnostics() {
        let secret = "do-not-leak-this-value";
        let source = FakeSource {
            variables: BTreeMap::from([("API_TOKEN".to_owned(), secret.to_owned())]),
        };
        let (_, redactor) = materialize_bundle(&source, "preprod", "/api")
            .await
            .unwrap();

        let diagnostic = redactor.redact(&format!("command failed with token {secret}"));
        assert!(!diagnostic.contains(secret));
        assert_eq!(diagnostic, "command failed with token [REDACTED]");
    }

    #[tokio::test]
    async fn dry_run_summary_contains_names_and_count_but_no_values() {
        let secret = "do-not-print-this-value";
        let source = FakeSource {
            variables: BTreeMap::from([
                ("API_TOKEN".to_owned(), secret.to_owned()),
                ("EMPTY".to_owned(), String::new()),
            ]),
        };
        let (variables, _) = materialize_bundle(&source, "preprod", "/api")
            .await
            .unwrap();

        let encoded = serde_json::to_string(&dry_run_summary(&variables)).unwrap();
        assert_eq!(
            encoded,
            r#"{"variable_count":2,"variable_names":["API_TOKEN","EMPTY"]}"#
        );
        assert!(!encoded.contains(secret));
    }

    #[test]
    fn source_errors_use_catalog_codes_without_stderr() {
        let status = failure_status(4);
        let secret = "stderr-secret-value";
        let error = ensure_source_succeeded(
            INFISICAL_SOURCE,
            status,
            format!("unauthorized: {secret}").as_bytes(),
        )
        .unwrap_err();

        assert_eq!(error.code, "secret_source_unauthorized");
        assert_eq!(error.exit_code(), 4);
        assert!(!error.message.contains(secret));
    }

    #[test]
    fn captured_stderr_is_fully_redacted() {
        let secret = "arbitrary-source-token";
        let redacted = redact_captured_stderr(&format!("request rejected: {secret}"));
        assert_eq!(redacted, "[REDACTED]");
        assert!(!redacted.contains(secret));
    }

    #[cfg(unix)]
    fn failure_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn failure_status(code: i32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code as u32)
    }
}
