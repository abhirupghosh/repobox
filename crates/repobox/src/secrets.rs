// P1B-4 builds the isolated materialization layer. P1B-7 wires it into stack execution.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use repobox_core::redaction::SecretRedactor;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const INFISICAL_SOURCE: &str = "Infisical";
const RAILWAY_SOURCE: &str = "Railway";
const SOURCE_COMMAND_TIMEOUT: Duration = Duration::from_mins(1);
const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIAGNOSTIC_BYTES: usize = 1024 * 1024;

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
        let (command, passthrough_environment) = infisical_command(environment, path);
        let output = capture_source_output(command, INFISICAL_SOURCE).await?;

        ensure_source_succeeded(INFISICAL_SOURCE, output.status, &output.stderr)?;
        let mut variables = parse_nul_environment(&output.stdout)?;
        remove_inherited_environment(&mut variables, &passthrough_environment)?;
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
        let command = railway_command(&self.service, environment);
        let output = capture_source_output(command, RAILWAY_SOURCE).await?;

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
    if variables.is_empty() {
        return Err(StackErrorCode::SecretBundleFailed
            .error("The configured secret source returned an empty bundle"));
    }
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

fn infisical_command(environment: &str, path: &str) -> (Command, BTreeMap<String, String>) {
    let mut command = Command::new("infisical");
    command.env_clear();
    command.kill_on_drop(true);
    command
        .arg("--silent")
        .arg("run")
        .arg(format!("--env={environment}"))
        .arg(format!("--path={path}"))
        .args(["--", "env", "-0"]);

    let passthrough = std::env::vars_os()
        .filter(|(name, _)| infisical_needs_environment(name))
        .collect::<Vec<_>>();
    let environment = passthrough
        .iter()
        .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value.to_str()?.to_owned())))
        .collect();
    command.envs(passthrough);
    (command, environment)
}

fn railway_command(service: &str, environment: &str) -> Command {
    let mut command = Command::new("railway");
    command.kill_on_drop(true);
    command.args(["variables", "-s", service, "-e", environment, "--json"]);
    command
}

fn remove_inherited_environment(
    variables: &mut BTreeMap<String, String>,
    inherited: &BTreeMap<String, String>,
) -> Result<()> {
    // `infisical run -- env -0` reports both injected secrets and the minimal environment
    // needed to launch the CLI. Remove unchanged passthrough values, but fail closed if the
    // bundle attempts to override a runtime/authentication key: silently dropping that value
    // would violate wholesale materialization, while accepting it could redirect later tools.
    for (name, inherited_value) in inherited {
        let Some(returned_value) = variables.get(name) else {
            continue;
        };
        if returned_value != inherited_value {
            return Err(bundle_failed(
                INFISICAL_SOURCE,
                "returned an unsafe runtime or authentication variable override",
            ));
        }
        variables.remove(name);
    }
    Ok(())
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

#[derive(Debug)]
struct SourceOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
enum CaptureError {
    Io,
    LimitExceeded,
}

async fn capture_source_output(command: Command, source: &str) -> Result<SourceOutput> {
    capture_source_output_with_policy(
        command,
        source,
        SOURCE_COMMAND_TIMEOUT,
        MAX_BUNDLE_BYTES,
        MAX_DIAGNOSTIC_BYTES,
    )
    .await
}

async fn capture_source_output_with_policy(
    mut command: Command,
    source: &str,
    command_timeout: Duration,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
) -> Result<SourceOutput> {
    // Both tools are network clients. Bound their lifetime and captured output so a stalled or
    // malformed source cannot hang the stack command or exhaust memory with secret-bearing data.
    command.kill_on_drop(true);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| source_unavailable(source, &error))?;
    let stdout = child
        .stdout
        .take()
        .expect("piped source stdout is available");
    let stderr = child
        .stderr
        .take()
        .expect("piped source stderr is available");

    let capture = timeout(command_timeout, async {
        tokio::try_join!(
            async { child.wait().await.map_err(|_| CaptureError::Io) },
            read_capped(stdout, max_stdout_bytes),
            read_capped(stderr, max_stderr_bytes),
        )
    })
    .await;

    match capture {
        Ok(Ok((status, stdout, stderr))) => Ok(SourceOutput {
            status,
            stdout,
            stderr,
        }),
        Ok(Err(CaptureError::LimitExceeded)) => {
            terminate_child(&mut child).await;
            Err(bundle_failed(
                source,
                "returned output larger than the safety limit",
            ))
        }
        Ok(Err(CaptureError::Io)) => {
            terminate_child(&mut child).await;
            Err(bundle_failed(source, "output could not be captured safely"))
        }
        Err(_) => {
            terminate_child(&mut child).await;
            Err(bundle_failed(
                source,
                "timed out while materializing the bundle",
            ))
        }
    }
}

async fn read_capped<R: AsyncRead + Unpin>(
    reader: R,
    limit: usize,
) -> std::result::Result<Vec<u8>, CaptureError> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| CaptureError::Io)?;
    if bytes.len() > limit {
        return Err(CaptureError::LimitExceeded);
    }
    Ok(bytes)
}

async fn terminate_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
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

    #[test]
    fn source_commands_are_silent_and_killed_when_cancelled() {
        let (infisical, _) = infisical_command("preprod", "/api");
        let infisical_args = infisical
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(infisical_args.first().map(String::as_str), Some("--silent"));
        assert!(infisical.get_kill_on_drop());

        let railway = railway_command("api", "preprod");
        assert!(railway.get_kill_on_drop());
    }

    #[test]
    fn inherited_environment_is_removed_but_overrides_fail_closed() {
        let inherited = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("INFISICAL_TOKEN".to_owned(), "auth-token".to_owned()),
        ]);
        let mut variables = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("INFISICAL_TOKEN".to_owned(), "auth-token".to_owned()),
            ("API_TOKEN".to_owned(), "bundle-token".to_owned()),
        ]);
        remove_inherited_environment(&mut variables, &inherited).unwrap();
        assert_eq!(
            variables,
            BTreeMap::from([("API_TOKEN".to_owned(), "bundle-token".to_owned())])
        );

        let secret = "must-not-leak";
        let mut overridden = BTreeMap::from([("PATH".to_owned(), secret.to_owned())]);
        let error = remove_inherited_environment(&mut overridden, &inherited).unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(!error.message.contains(secret));
    }

    #[tokio::test]
    async fn capped_reader_rejects_oversized_output() {
        assert_eq!(read_capped(&b"four"[..], 4).await.unwrap(), b"four");
        assert!(matches!(
            read_capped(&b"oversized"[..], 4).await,
            Err(CaptureError::LimitExceeded)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn source_capture_times_out_without_exposing_output() {
        let mut command = Command::new("sh");
        command
            .kill_on_drop(true)
            .args(["-c", "while :; do :; done"]);
        let error = capture_source_output_with_policy(
            command,
            INFISICAL_SOURCE,
            Duration::from_millis(25),
            1024,
            1024,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(error.message.contains("timed out"));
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
    async fn empty_bundle_fails_with_catalog_error() {
        let source = FakeSource {
            variables: BTreeMap::new(),
        };
        let error = materialize_bundle(&source, "preprod", "/api")
            .await
            .unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert_eq!(error.exit_code(), 1);
        assert!(error.suggestion.is_some());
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
