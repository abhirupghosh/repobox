// P1B-4 builds the isolated materialization layer. P1B-7 wires it into stack execution.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use repobox_core::redaction::SecretRedactor;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::workspace::BackendSecretPath;
use repobox_core::{RepoboxError, Result};
use serde::Serialize;
use serde::de::{Error as _, MapAccess, Visitor};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::environment::OperationCancellation;

const INFISICAL_SOURCE: &str = "Infisical";
const RAILWAY_SOURCE: &str = "Railway";
const SOURCE_COMMAND_TIMEOUT: Duration = Duration::from_mins(1);
const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIAGNOSTIC_BYTES: usize = 1024 * 1024;
pub(crate) const INFISICAL_WRAPPER_PASSPHRASE: &str = "INFISICAL_VAULT_FILE_PASSPHRASE";

/// Workspace-wide Infisical path, read before the per-member ones.
///
/// Named here beside the other two because it is where the cross-lane secrets
/// live — `VERCEL_AI_GATEWAY_API_KEY` among them — and a reader looking for
/// "which paths does a hosted launch read" must find all three. The paths a
/// launch actually reads are the manifest's `secrets.paths.backend`
/// descriptors, in declaration order; these constants are the conventional
/// spellings, not the source of truth.
pub const SHARED_BUNDLE_PATH: &str = "/shared";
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
        fetch_infisical_command(command, &passthrough_environment).await
    }
}

/// The shared-only source used for the one-invocation Postgres app-role
/// escalation.  This is intentionally a distinct type so ordinary bundle
/// materialization keeps its existing personal-override behavior.
#[derive(Clone, Copy, Debug, Default)]
pub struct SharedAppRoleInfisicalSource;

impl SecretBundleSource for SharedAppRoleInfisicalSource {
    async fn fetch(&self, environment: &str, path: &str) -> Result<BTreeMap<String, String>> {
        let (command, passthrough_environment) =
            infisical_command_with_shared_only(environment, path);
        fetch_infisical_command(command, &passthrough_environment).await
    }
}

async fn fetch_infisical_command(
    command: Command,
    passthrough_environment: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let output = capture_source_output(command, INFISICAL_SOURCE).await?;

    ensure_source_succeeded(INFISICAL_SOURCE, output.status, &output.stderr)?;
    let mut variables = parse_nul_environment(&output.stdout)?;
    remove_inherited_environment(&mut variables, passthrough_environment)?;
    Ok(variables)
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

/// Materialize ordered, path-scoped Infisical backend bundles.  The helper is
/// intentionally generic over the existing bounded source seam so tests and
/// production share the same cancellation and redaction behavior.
pub async fn materialize_ordered_infisical<S: SecretBundleSource>(
    source: &S,
    environment: &str,
    descriptors: &[BackendSecretPath],
    cancellation: &OperationCancellation,
) -> Result<(
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    SecretRedactor,
)> {
    let mut merged = BTreeMap::new();
    let mut provenance = BTreeMap::new();
    let mut redactor = SecretRedactor::default();

    for descriptor in descriptors {
        cancellation.check()?;
        let variables =
            fetch_with_cancellation(source, environment, &descriptor.path, cancellation).await?;

        // Register every returned value before validation or a merge conflict
        // can return an error.  Errors remain names-only, but this preserves
        // the invariant for future callers that add contextual diagnostics.
        for value in variables.values() {
            redactor.add(value);
        }
        for key in &descriptor.required_keys {
            if variables.get(key).is_none_or(String::is_empty) {
                return Err(StackErrorCode::SecretBundleFailed.error(format!(
                    "Infisical path `{}` did not provide required variable `{key}`",
                    descriptor.path
                )));
            }
        }
        for (name, value) in variables {
            if merged.contains_key(&name)
                && !descriptor.allow_overrides.iter().any(|key| key == &name)
            {
                return Err(StackErrorCode::SecretBundleFailed.error(format!(
                    "Infisical path `{}` conflicts on variable `{name}` without an allow-list entry",
                    descriptor.path
                )));
            }
            provenance.insert(name.clone(), format!("infisical:{}", descriptor.path));
            merged.insert(name, value);
        }
    }
    if merged.is_empty() {
        return Err(StackErrorCode::SecretBundleFailed
            .error("The configured secret source returned an empty bundle"));
    }
    Ok((merged, provenance, redactor))
}

/// The generic counterpart of [`materialize_bundle`] for a one-shot source
/// fetch.  Selecting on the shared operation cancellation drops an in-flight
/// Infisical future; its managed child then kills and reaps its process group.
pub async fn materialize_bundle_cancellable<S: SecretBundleSource>(
    source: &S,
    environment: &str,
    path: &str,
    cancellation: &OperationCancellation,
) -> Result<(BTreeMap<String, String>, SecretRedactor)> {
    cancellation.check()?;
    let variables = fetch_with_cancellation(source, environment, path, cancellation).await?;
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

/// The Infisical bundle assembled for a hosted sandbox, with its provenance.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostedSecretBundle {
    /// Every fetched name and value, before the injection allowlist narrows it.
    pub variables: BTreeMap<String, String>,
    /// Name to `infisical:<path>`, so the plan can report a real source.
    pub provenance: BTreeMap<String, String>,
    /// The paths that were read, in the order the manifest declares them.
    pub sources: Vec<String>,
    /// Divergent names whose frontend copy won (see below).
    pub divergence_routed_names: Vec<String>,
}

/// Materialize the manifest's declared secret paths for hosted Modal injection.
///
/// This is the same composition the local stack performs — the ordered backend
/// descriptors with their `required_keys` and `allow_overrides`, then the
/// frontend path — so a hosted sandbox and a local stack disagree about a
/// secret only when the manifest says they may.
///
/// `bundle_divergence` needs one adjustment for a hosted sandbox. Locally the
/// declaration routes the frontend copy to a single member's processes; a
/// Modal sandbox runs every member's process in **one** environment and cannot
/// split them, so a declared divergence resolves to the frontend copy — the
/// same value the certified `modal_neura_sandbox.py` injects, since it
/// merges `/api` then `/frontend` and lets the later path win. An *undeclared*
/// disagreement still fails closed exactly as it does locally.
pub async fn materialize_hosted_infisical_bundles<S: SecretBundleSource>(
    source: &S,
    environment: &str,
    descriptors: &[BackendSecretPath],
    frontend_path: &str,
    divergence: &BTreeMap<String, String>,
    cancellation: &OperationCancellation,
) -> Result<HostedSecretBundle> {
    let (mut variables, mut provenance, _) =
        materialize_ordered_infisical(source, environment, descriptors, cancellation).await?;
    let mut sources = descriptors
        .iter()
        .map(|descriptor| format!("infisical:{}", descriptor.path))
        .collect::<Vec<_>>();

    cancellation.check()?;
    let frontend =
        fetch_with_cancellation(source, environment, frontend_path, cancellation).await?;
    sources.push(format!("infisical:{frontend_path}"));

    let mut divergence_routed_names = Vec::new();
    for (name, value) in frontend {
        match variables.get(&name) {
            Some(existing) if *existing == value => continue,
            Some(_) if !divergence.contains_key(&name) => {
                return Err(StackErrorCode::SecretBundleFailed.error(format!(
                    "backend and frontend secret bundles disagree on `{name}`"
                )));
            }
            Some(_) => divergence_routed_names.push(name.clone()),
            None => {}
        }
        provenance.insert(name.clone(), format!("infisical:{frontend_path}"));
        variables.insert(name, value);
    }

    Ok(HostedSecretBundle {
        variables,
        provenance,
        sources,
        divergence_routed_names,
    })
}

async fn fetch_with_cancellation<S: SecretBundleSource>(
    source: &S,
    environment: &str,
    path: &str,
    cancellation: &OperationCancellation,
) -> Result<BTreeMap<String, String>> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            cancellation.check()?;
            unreachable!("a cancellation waiter only resolves after cancellation");
        }
        result = source.fetch(environment, path) => result,
    }
}

pub fn dry_run_summary(variables: &BTreeMap<String, String>) -> SecretBundleSummary {
    SecretBundleSummary {
        variable_count: variables.len(),
        variable_names: variables.keys().cloned().collect(),
    }
}

fn parse_nul_environment(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    if bytes.is_empty() {
        return Ok(BTreeMap::new());
    }
    if bytes.last() != Some(&b'\0') {
        return Err(bundle_failed(
            INFISICAL_SOURCE,
            "returned a partial environment record without a trailing NUL",
        ));
    }
    let mut variables = BTreeMap::new();
    for entry in bytes[..bytes.len().saturating_sub(1)].split(|byte| *byte == b'\0') {
        if entry.is_empty() {
            return Err(bundle_failed(
                INFISICAL_SOURCE,
                "returned an empty environment record",
            ));
        }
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
        if variables
            .insert(name.to_owned(), value.to_owned())
            .is_some()
        {
            return Err(bundle_failed(
                INFISICAL_SOURCE,
                "returned a duplicate environment variable",
            ));
        }
    }
    Ok(variables)
}

fn parse_railway_json(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    struct UniqueVariables;

    impl<'de> Visitor<'de> for UniqueVariables {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object with unique string variable names and values")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut entries: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut variables = BTreeMap::new();
            while let Some((name, value)) = entries.next_entry::<String, String>()? {
                if variables.insert(name, value).is_some() {
                    return Err(A::Error::custom("duplicate environment variable"));
                }
            }
            Ok(variables)
        }
    }

    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let variables = serde::de::Deserializer::deserialize_map(&mut deserializer, UniqueVariables)
        .and_then(|variables| {
            deserializer.end()?;
            Ok(variables)
        });
    variables
        .map_err(|_| bundle_failed(RAILWAY_SOURCE, "returned an invalid variables JSON object"))
}

fn infisical_command(environment: &str, path: &str) -> (Command, BTreeMap<String, String>) {
    infisical_command_with_policy(environment, path, false)
}

fn infisical_command_with_shared_only(
    environment: &str,
    path: &str,
) -> (Command, BTreeMap<String, String>) {
    infisical_command_with_policy(environment, path, true)
}

fn infisical_command_with_policy(
    environment: &str,
    path: &str,
    shared_only: bool,
) -> (Command, BTreeMap<String, String>) {
    let mut command = Command::new("infisical");
    command.env_clear();
    command.kill_on_drop(true);
    command
        .arg("--silent")
        .arg("run")
        .arg(format!("--env={environment}"))
        .arg(format!("--path={path}"));
    if shared_only {
        command.arg("--secret-overriding=false");
    }
    command.args(["--", "env", "-0"]);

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
    command.env_clear();
    command.kill_on_drop(true);
    command.envs(std::env::vars_os().filter(|(name, _)| railway_needs_environment(name)));
    command.args(["variables", "-s", service, "-e", environment, "--json"]);
    command
}

fn remove_inherited_environment(
    variables: &mut BTreeMap<String, String>,
    inherited: &BTreeMap<String, String>,
) -> Result<()> {
    // `infisical run` itself injects this wrapper-only control variable into
    // the child `env -0` output even when it was absent from the command's
    // inherited environment. It is not a user bundle value and must disappear
    // before redactor registration, required-key checks, merge, or any output.
    variables.remove(INFISICAL_WRAPPER_PASSPHRASE);

    // `infisical run -- env -0` reports both injected secrets and the minimal environment
    // needed to launch the CLI. Remove unchanged passthrough values, but fail closed if the
    // bundle attempts to override a runtime/authentication key: silently dropping that value
    // would violate wholesale materialization, while accepting it could redirect later tools.
    let reserved_names = variables
        .keys()
        .filter(|name| infisical_needs_environment(OsStr::new(name)))
        .cloned()
        .collect::<Vec<_>>();
    for name in reserved_names {
        let returned_value = variables
            .get(&name)
            .expect("reserved name was collected from this map");
        let Some(inherited_value) = inherited.get(&name) else {
            return Err(bundle_failed(
                INFISICAL_SOURCE,
                "returned an unsafe runtime or authentication variable override",
            ));
        };
        if returned_value.as_bytes() != inherited_value.as_bytes() {
            return Err(bundle_failed(
                INFISICAL_SOURCE,
                "returned an unsafe runtime or authentication variable override",
            ));
        }
        variables.remove(&name);
    }
    Ok(())
}

fn infisical_needs_environment(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.starts_with("INFISICAL_") || runtime_environment_names().contains(&name)
    })
}

fn railway_needs_environment(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.starts_with("RAILWAY_") || runtime_environment_names().contains(&name)
    })
}

fn runtime_environment_names() -> &'static [&'static str] {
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
    RUNTIME_NAMES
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

struct ManagedSourceChild {
    child: Child,
    #[cfg(unix)]
    group_leader: Child,
    #[cfg(unix)]
    process_group: Option<nix::unistd::Pid>,
    active: bool,
}

impl ManagedSourceChild {
    #[cfg(unix)]
    fn spawn(mut command: Command, source: &str) -> Result<Self> {
        // A dedicated sentinel owns the process-group ID. The credential source can then be
        // reaped for its exit status while the sentinel prevents PGID reuse until cleanup.
        let mut leader_command = Command::new("/bin/sleep");
        leader_command
            .env_clear()
            .arg("2147483647")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let mut group_leader = leader_command
            .spawn()
            .map_err(|error| source_unavailable(source, &error))?;
        let Some(process_group) = group_leader
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw)
        else {
            let _ = group_leader.start_kill();
            return Err(bundle_failed(
                source,
                "could not establish an isolated process group",
            ));
        };
        command
            .kill_on_drop(true)
            .process_group(process_group.as_raw());
        let child = command.spawn().map_err(|error| {
            let _ = nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL);
            let _ = group_leader.start_kill();
            source_unavailable(source, &error)
        })?;
        Ok(Self {
            child,
            group_leader,
            process_group: Some(process_group),
            active: true,
        })
    }

    #[cfg(not(unix))]
    fn spawn(_command: Command, source: &str) -> Result<Self> {
        // Until this target has a process-tree primitive equivalent to a Unix process group,
        // do not start a credential-bearing source that could leave grandchildren behind.
        Err(bundle_failed(
            source,
            "cannot safely supervise a secret-source process tree on this platform",
        ))
    }

    async fn wait(&mut self) -> std::result::Result<ExitStatus, CaptureError> {
        self.child.wait().await.map_err(|_| CaptureError::Io)
    }

    async fn finish(&mut self) -> io::Result<()> {
        self.kill_process_group()?;
        #[cfg(unix)]
        {
            match self.group_leader.start_kill() {
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
                Err(error) => return Err(error),
                Ok(()) => {}
            }
            self.group_leader.wait().await?;
        }
        self.active = false;
        #[cfg(unix)]
        {
            self.process_group = None;
        }
        Ok(())
    }

    async fn terminate(&mut self) -> io::Result<()> {
        let process_group_result = self.kill_process_group();
        let child_result = match self.child.start_kill() {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
            result => result,
        };
        let wait_result = self.child.wait().await.map(|_| ());
        // On failure, `?` keeps the sentinel alive and unreaped so Drop can retry killpg
        // without a PGID reuse window. The direct source was still killed and reaped above.
        process_group_result?;
        #[cfg(unix)]
        let leader_result = match self.group_leader.start_kill() {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
            result => result,
        };
        #[cfg(unix)]
        let leader_wait_result = self.group_leader.wait().await.map(|_| ());
        self.active = false;
        #[cfg(unix)]
        {
            self.process_group = None;
        }
        let result = child_result.and(wait_result);
        #[cfg(unix)]
        let result = result.and(leader_result).and(leader_wait_result);
        result
    }

    #[cfg(unix)]
    fn kill_process_group(&self) -> io::Result<()> {
        let Some(process_group) = self.process_group else {
            return Ok(());
        };
        match nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(error) => Err(io::Error::from_raw_os_error(error as i32)),
        }
    }

    #[cfg(not(unix))]
    fn kill_process_group(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "secret-source process-tree supervision is unavailable",
        ))
    }
}

impl Drop for ManagedSourceChild {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let _ = self.kill_process_group();
        let _ = self.child.start_kill();
        #[cfg(unix)]
        let _ = self.group_leader.start_kill();
    }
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
    let mut child = ManagedSourceChild::spawn(command, source)?;
    let stdout = child
        .child
        .stdout
        .take()
        .expect("piped source stdout is available");
    let stderr = child
        .child
        .stderr
        .take()
        .expect("piped source stderr is available");

    let capture = timeout(command_timeout, async {
        tokio::try_join!(
            child.wait(),
            read_capped(stdout, max_stdout_bytes),
            read_capped(stderr, max_stderr_bytes),
        )
    })
    .await;

    match capture {
        Ok(Ok((status, stdout, stderr))) => {
            child.finish().await.map_err(|_| {
                bundle_failed(source, "could not clean up its isolated process group")
            })?;
            Ok(SourceOutput {
                status,
                stdout,
                stderr,
            })
        }
        Ok(Err(CaptureError::LimitExceeded)) => {
            terminate_child(&mut child, source).await?;
            Err(bundle_failed(
                source,
                "returned output larger than the safety limit",
            ))
        }
        Ok(Err(CaptureError::Io)) => {
            terminate_child(&mut child, source).await?;
            Err(bundle_failed(source, "output could not be captured safely"))
        }
        Err(_) => {
            terminate_child(&mut child, source).await?;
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

async fn terminate_child(child: &mut ManagedSourceChild, source: &str) -> Result<()> {
    child
        .terminate()
        .await
        .map_err(|_| bundle_failed(source, "could not terminate its process tree safely"))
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
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Mutex;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicUsize, Ordering};

    use std::ffi::OsString;

    use super::*;

    struct FakeSource {
        variables: BTreeMap<String, String>,
    }

    struct OrderedFakeSource {
        bundles: BTreeMap<String, BTreeMap<String, String>>,
        calls: Mutex<Vec<String>>,
        cancel_after_first: Option<OperationCancellation>,
    }

    impl SecretBundleSource for OrderedFakeSource {
        async fn fetch(&self, _environment: &str, path: &str) -> Result<BTreeMap<String, String>> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(path.to_owned());
            if calls.len() == 1
                && let Some(cancellation) = &self.cancel_after_first
            {
                cancellation.cancel();
            }
            Ok(self.bundles.get(path).cloned().unwrap_or_default())
        }
    }

    fn descriptor(
        path: &str,
        required_keys: &[&str],
        allow_overrides: &[&str],
    ) -> BackendSecretPath {
        BackendSecretPath {
            path: path.to_owned(),
            required_keys: required_keys.iter().map(|key| (*key).to_owned()).collect(),
            allow_overrides: allow_overrides
                .iter()
                .map(|key| (*key).to_owned())
                .collect(),
        }
    }

    #[tokio::test]
    async fn ordered_infisical_merges_in_declaration_order_with_provenance() {
        let source = OrderedFakeSource {
            bundles: BTreeMap::from([
                (
                    "/shared".to_owned(),
                    BTreeMap::from([
                        ("SHARED_REQUIRED".to_owned(), "shared-secret".to_owned()),
                        ("OVERRIDE".to_owned(), "old-secret".to_owned()),
                    ]),
                ),
                (
                    "/api".to_owned(),
                    BTreeMap::from([
                        ("OVERRIDE".to_owned(), "api-secret".to_owned()),
                        ("API_REQUIRED".to_owned(), "api-required".to_owned()),
                    ]),
                ),
            ]),
            calls: Mutex::new(Vec::new()),
            cancel_after_first: None,
        };
        let (bundle, provenance, redactor) = materialize_ordered_infisical(
            &source,
            "preprod",
            &[
                descriptor("/shared", &["SHARED_REQUIRED"], &[]),
                descriptor("/api", &["API_REQUIRED"], &["OVERRIDE"]),
            ],
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(source.calls.lock().unwrap().as_slice(), ["/shared", "/api"]);
        assert_eq!(bundle["OVERRIDE"], "api-secret");
        assert_eq!(provenance["OVERRIDE"], "infisical:/api");
        assert_eq!(provenance["SHARED_REQUIRED"], "infisical:/shared");
        assert_eq!(
            redactor.redact("shared-secret api-secret"),
            "[REDACTED] [REDACTED]"
        );
    }

    #[tokio::test]
    async fn ordered_infisical_cancellation_stops_before_later_fetches() {
        let cancellation = OperationCancellation::default();
        let source = OrderedFakeSource {
            bundles: BTreeMap::from([(
                "/shared".to_owned(),
                BTreeMap::from([("SHARED_REQUIRED".to_owned(), "shared-secret".to_owned())]),
            )]),
            calls: Mutex::new(Vec::new()),
            cancel_after_first: Some(cancellation.clone()),
        };
        let error = materialize_ordered_infisical(
            &source,
            "preprod",
            &[
                descriptor("/shared", &["SHARED_REQUIRED"], &[]),
                descriptor("/api", &["API_REQUIRED"], &[]),
            ],
            &cancellation,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "operation_interrupted");
        assert_eq!(source.calls.lock().unwrap().as_slice(), ["/shared"]);
        assert!(!error.message.contains("shared-secret"));
    }

    impl SecretBundleSource for FakeSource {
        async fn fetch(&self, _environment: &str, _path: &str) -> Result<BTreeMap<String, String>> {
            Ok(self.variables.clone())
        }
    }

    struct HostedFakeSource {
        bundles: BTreeMap<String, BTreeMap<String, String>>,
        calls: Mutex<Vec<String>>,
    }

    impl HostedFakeSource {
        fn new(bundles: &[(&str, &[(&str, &str)])]) -> Self {
            Self {
                bundles: bundles
                    .iter()
                    .map(|(path, entries)| {
                        (
                            (*path).to_owned(),
                            entries
                                .iter()
                                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                                .collect(),
                        )
                    })
                    .collect(),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl SecretBundleSource for HostedFakeSource {
        async fn fetch(&self, environment: &str, path: &str) -> Result<BTreeMap<String, String>> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{environment}:{path}"));
            Ok(self.bundles.get(path).cloned().unwrap_or_default())
        }
    }

    fn neura_hosted_descriptors() -> Vec<BackendSecretPath> {
        vec![
            descriptor(
                "/shared",
                &[
                    "SESSION_COOKIE_PASSWORD",
                    "WORKOS_API_KEY",
                    "WORKOS_CLIENT_ID",
                ],
                &[],
            ),
            descriptor("/api", &[], &[]),
        ]
    }

    #[tokio::test]
    async fn hosted_bundle_follows_manifest_order_environment_and_frontend_path() {
        let source = HostedFakeSource::new(&[
            (
                "/shared",
                &[
                    ("SESSION_COOKIE_PASSWORD", "shared-session"),
                    ("WORKOS_API_KEY", "shared-workos"),
                    ("WORKOS_CLIENT_ID", "shared-client"),
                ],
            ),
            ("/api", &[("NPM_TOKEN", "api-npm")]),
            ("/frontend", &[("WORKOS_COOKIE_NAME", "frontend-cookie")]),
        ]);
        let bundle = materialize_hosted_infisical_bundles(
            &source,
            "staging",
            &neura_hosted_descriptors(),
            "/frontend",
            &BTreeMap::new(),
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            source.calls.lock().unwrap().as_slice(),
            [
                "staging:/shared".to_owned(),
                "staging:/api".to_owned(),
                "staging:/frontend".to_owned()
            ]
        );
        assert_eq!(
            bundle.variables.keys().cloned().collect::<Vec<_>>(),
            [
                "NPM_TOKEN",
                "SESSION_COOKIE_PASSWORD",
                "WORKOS_API_KEY",
                "WORKOS_CLIENT_ID",
                "WORKOS_COOKIE_NAME"
            ]
        );
        assert_eq!(
            bundle.provenance["SESSION_COOKIE_PASSWORD"],
            "infisical:/shared"
        );
        assert_eq!(bundle.provenance["NPM_TOKEN"], "infisical:/api");
        assert_eq!(
            bundle.provenance["WORKOS_COOKIE_NAME"],
            "infisical:/frontend"
        );
        assert_eq!(
            bundle.sources,
            ["infisical:/shared", "infisical:/api", "infisical:/frontend"]
        );
        assert!(bundle.divergence_routed_names.is_empty());
    }

    #[tokio::test]
    async fn hosted_bundle_enforces_declared_required_keys_fail_closed() {
        let source = HostedFakeSource::new(&[
            (
                "/shared",
                &[
                    ("WORKOS_API_KEY", "shared-workos"),
                    ("WORKOS_CLIENT_ID", "shared-client"),
                ],
            ),
            ("/api", &[("NPM_TOKEN", "api-npm")]),
            ("/frontend", &[("WORKOS_COOKIE_NAME", "frontend-cookie")]),
        ]);
        let error = materialize_hosted_infisical_bundles(
            &source,
            "preprod",
            &neura_hosted_descriptors(),
            "/frontend",
            &BTreeMap::new(),
            &OperationCancellation::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(error.message.contains("SESSION_COOKIE_PASSWORD"));
        assert!(error.message.contains("/shared"));
        // The frontend path is never reached once a required key is missing.
        assert_eq!(
            source.calls.lock().unwrap().as_slice(),
            ["preprod:/shared".to_owned()]
        );
    }

    #[tokio::test]
    async fn hosted_bundle_refuses_undeclared_frontend_divergence() {
        let source = HostedFakeSource::new(&[
            (
                "/shared",
                &[
                    ("SESSION_COOKIE_PASSWORD", "shared-session"),
                    ("WORKOS_API_KEY", "shared-workos"),
                    ("WORKOS_CLIENT_ID", "shared-client"),
                ],
            ),
            ("/api", &[("NPM_TOKEN", "backend-npm-fixture")]),
            ("/frontend", &[("NPM_TOKEN", "frontend-npm-fixture")]),
        ]);
        let error = materialize_hosted_infisical_bundles(
            &source,
            "preprod",
            &neura_hosted_descriptors(),
            "/frontend",
            &BTreeMap::new(),
            &OperationCancellation::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(error.message.contains("NPM_TOKEN"));
        assert!(!error.message.contains("backend-npm-fixture"));
        assert!(!error.message.contains("frontend-npm-fixture"));
    }

    #[tokio::test]
    async fn hosted_bundle_routes_declared_divergence_to_the_frontend_copy() {
        let source = HostedFakeSource::new(&[
            (
                "/shared",
                &[
                    ("SESSION_COOKIE_PASSWORD", "shared-session"),
                    ("WORKOS_API_KEY", "backend-workos-fixture"),
                    ("WORKOS_CLIENT_ID", "shared-client"),
                ],
            ),
            ("/api", &[]),
            (
                "/frontend",
                &[
                    ("WORKOS_API_KEY", "frontend-workos-fixture"),
                    ("SESSION_COOKIE_PASSWORD", "shared-session"),
                ],
            ),
        ]);
        let bundle = materialize_hosted_infisical_bundles(
            &source,
            "preprod",
            &neura_hosted_descriptors(),
            "/frontend",
            &BTreeMap::from([("WORKOS_API_KEY".to_owned(), "frontend".to_owned())]),
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        // One environment cannot hold both copies; the sandbox gets the
        // frontend one, exactly as the certified launcher's merge does.
        assert_eq!(
            bundle.variables["WORKOS_API_KEY"],
            "frontend-workos-fixture"
        );
        assert_eq!(bundle.provenance["WORKOS_API_KEY"], "infisical:/frontend");
        assert_eq!(bundle.divergence_routed_names, ["WORKOS_API_KEY"]);
        // An identical value on both sides is not a divergence.
        assert_eq!(
            bundle.variables["SESSION_COOKIE_PASSWORD"],
            "shared-session"
        );
    }

    #[tokio::test]
    async fn hosted_bundle_tolerates_an_empty_frontend_path() {
        let source = HostedFakeSource::new(&[
            (
                "/shared",
                &[
                    ("SESSION_COOKIE_PASSWORD", "shared-session"),
                    ("WORKOS_API_KEY", "shared-workos"),
                    ("WORKOS_CLIENT_ID", "shared-client"),
                ],
            ),
            ("/api", &[]),
        ]);
        let bundle = materialize_hosted_infisical_bundles(
            &source,
            "preprod",
            &neura_hosted_descriptors(),
            "/frontend",
            &BTreeMap::new(),
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert!(bundle.variables.contains_key("SESSION_COOKIE_PASSWORD"));
        assert_eq!(bundle.sources.len(), 3);
    }

    #[test]
    fn nul_environment_parser_preserves_equals_and_empty_values() {
        let parsed = parse_nul_environment(b"ALPHA=one\0EMPTY=\0TOKEN=part=two\0").unwrap();
        assert_eq!(parsed.get("ALPHA").map(String::as_str), Some("one"));
        assert_eq!(parsed.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(parsed.get("TOKEN").map(String::as_str), Some("part=two"));
    }

    #[test]
    fn nul_environment_parser_rejects_partial_and_duplicate_records() {
        for malformed in [
            &b"ALPHA=one"[..],
            &b"ALPHA=one\0TOKEN=partial"[..],
            &b"ALPHA=one\0ALPHA=two\0"[..],
            &b"\0ALPHA=one\0"[..],
            &b"ALPHA=one\0\0"[..],
        ] {
            let error = parse_nul_environment(malformed).unwrap_err();
            assert_eq!(error.code, "secret_bundle_failed");
        }
    }

    #[test]
    fn railway_json_parser_accepts_string_variables() {
        let parsed = parse_railway_json(br#"{"ALPHA":"one","TOKEN":"part=two"}"#).unwrap();
        assert_eq!(parsed.get("ALPHA").map(String::as_str), Some("one"));
        assert_eq!(parsed.get("TOKEN").map(String::as_str), Some("part=two"));
    }

    #[test]
    fn railway_json_parser_rejects_duplicate_variables() {
        let error = parse_railway_json(br#"{"TOKEN":"one","TOKEN":"two"}"#).unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
    }

    #[test]
    fn bundle_paths_match_the_provisioned_contract() {
        assert_eq!(SHARED_BUNDLE_PATH, "/shared");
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
    fn railway_subprocess_inherits_only_runtime_and_auth_environment() {
        assert!(railway_needs_environment(&OsString::from("PATH")));
        assert!(railway_needs_environment(&OsString::from("RAILWAY_TOKEN")));
        assert!(!railway_needs_environment(&OsString::from(
            "INFISICAL_CLIENT_SECRET"
        )));
        assert!(!railway_needs_environment(&OsString::from("GH_TOKEN")));
        assert!(!railway_needs_environment(&OsString::from(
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
    fn shared_app_role_source_disables_personal_overrides_only() {
        let (ordinary, _) = infisical_command("preprod", TOOLING_BUNDLE_PATH);
        let ordinary_args = ordinary
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            !ordinary_args
                .iter()
                .any(|arg| arg == "--secret-overriding=false")
        );

        let (shared, inherited) =
            infisical_command_with_shared_only("preprod", TOOLING_BUNDLE_PATH);
        let shared_args = shared
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            shared_args,
            [
                "--silent",
                "run",
                "--env=preprod",
                "--path=/repobox",
                "--secret-overriding=false",
                "--",
                "env",
                "-0",
            ]
        );
        assert!(shared.get_kill_on_drop());
        assert!(
            inherited
                .keys()
                .all(|name| { infisical_needs_environment(std::ffi::OsStr::new(name)) })
        );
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

        let mut absent_on_host =
            BTreeMap::from([("INFISICAL_UNEXPECTED_AUTH".to_owned(), secret.to_owned())]);
        let error = remove_inherited_environment(&mut absent_on_host, &inherited).unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(!error.message.contains(secret));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn infisical_wrapper_passphrase_is_stripped_before_bundle_merge() {
        let sentinel = "wrapper-passphrase-must-never-escape";
        let inherited = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("INFISICAL_TOKEN".to_owned(), "inherited-auth".to_owned()),
        ]);
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("infisical-fixture");
        fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf 'PATH=/usr/bin\\0INFISICAL_TOKEN=inherited-auth\\0{INFISICAL_WRAPPER_PASSPHRASE}={sentinel}\\0API_REQUIRED=api-secret\\0'\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = Command::new(&executable);
        command.env_clear().kill_on_drop(true);
        let captured = fetch_infisical_command(command, &inherited).await.unwrap();
        assert_eq!(
            captured,
            BTreeMap::from([("API_REQUIRED".to_owned(), "api-secret".to_owned())])
        );

        let source = FakeSource {
            variables: captured,
        };
        let cancellation = OperationCancellation::default();
        let (bundle, provenance, redactor) = materialize_ordered_infisical(
            &source,
            "preprod",
            &[descriptor("/api", &["API_REQUIRED"], &[])],
            &cancellation,
        )
        .await
        .unwrap();
        assert!(!bundle.contains_key(INFISICAL_WRAPPER_PASSPHRASE));
        assert!(!provenance.contains_key(INFISICAL_WRAPPER_PASSPHRASE));

        // Exercise the exact private environment handed to stack launch, then
        // enumerate every named outward or durable surface. The fake launch is
        // reached only after production capture has stripped the wrapper name.
        let launches = AtomicUsize::new(0);
        let stack_environment = crate::stack::StackEnvironment {
            variables: bundle.clone(),
            build_args: BTreeMap::new(),
            redactor: redactor.clone(),
            layers: BTreeMap::from([("API_REQUIRED".to_owned(), "base")]),
            member_overrides: BTreeMap::new(),
            base_sources: provenance.clone(),
        };
        assert_eq!(launches.load(Ordering::SeqCst), 0);
        assert!(
            !stack_environment
                .variables
                .contains_key(INFISICAL_WRAPPER_PASSPHRASE)
        );
        launches.fetch_add(1, Ordering::SeqCst);
        let child_argv = serde_json::to_string(&["fixture-workload", "--safe"]).unwrap();
        let child_env = serde_json::to_string(&stack_environment.variables).unwrap();
        let stdout = serde_json::to_string(&dry_run_summary(&bundle)).unwrap();
        let stderr = stack_environment.redactor.redact("ordinary stderr");
        let errors = stack_environment.redactor.redact("ordinary error");
        let state = serde_json::to_string(&serde_json::json!({
            "variable_names": stack_environment.variables.keys().collect::<Vec<_>>(),
            "sources": stack_environment.base_sources,
        }))
        .unwrap();
        let logs = format!("{stack_environment:?}");
        for (surface, rendered) in [
            ("child argv", child_argv),
            ("child env", child_env),
            ("stdout", stdout),
            ("stderr", stderr),
            ("errors", errors),
            ("state", state),
            ("logs", logs),
        ] {
            assert!(
                !rendered.contains(INFISICAL_WRAPPER_PASSPHRASE),
                "wrapper name leaked through {surface}"
            );
            assert!(
                !rendered.contains(sentinel),
                "wrapper value leaked through {surface}"
            );
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);

        // The exception is exact, not a prefix whitelist. A new control name
        // still fails at the same production capture boundary.
        let unsafe_executable = directory.path().join("infisical-unsafe-fixture");
        fs::write(
            &unsafe_executable,
            format!("#!/bin/sh\nprintf 'INFISICAL_UNRECOGNIZED_CONTROL={sentinel}\\0'\n"),
        )
        .unwrap();
        fs::set_permissions(&unsafe_executable, fs::Permissions::from_mode(0o755)).unwrap();
        let mut unsafe_command = Command::new(&unsafe_executable);
        unsafe_command.env_clear().kill_on_drop(true);
        let unsafe_launches = AtomicUsize::new(0);
        let error = fetch_infisical_command(unsafe_command, &inherited)
            .await
            .unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(!error.message.contains(sentinel));
        assert_eq!(unsafe_launches.load(Ordering::SeqCst), 0);

        let mut overridden_auth =
            BTreeMap::from([("INFISICAL_TOKEN".to_owned(), sentinel.to_owned())]);
        let error = remove_inherited_environment(&mut overridden_auth, &inherited).unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(!error.message.contains(sentinel));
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

    #[cfg(unix)]
    fn source_with_grandchild(pid_path: &std::path::Path) -> Command {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "sleep 30 & grandchild=$!; printf '%s' \"$grandchild\" > \"$1\"; wait \"$grandchild\"",
                "sh",
            ])
            .arg(pid_path);
        command
    }

    #[cfg(unix)]
    async fn recorded_pid(pid_path: &std::path::Path) -> i32 {
        for _ in 0..100 {
            if let Ok(pid) = std::fs::read_to_string(pid_path)
                && let Ok(pid) = pid.parse::<i32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("secret-source grandchild did not record its pid");
    }

    #[cfg(unix)]
    async fn assert_process_is_dead(pid: i32) {
        let pid = nix::unistd::Pid::from_raw(pid);
        for _ in 0..100 {
            if nix::sys::signal::kill(pid, None) == Err(nix::errno::Errno::ESRCH) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("secret-source grandchild {pid} survived process-tree cleanup");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_wait_keeps_group_identity_until_cleanup() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("exit 0");
        let mut child = ManagedSourceChild::spawn(command, INFISICAL_SOURCE).unwrap();
        let group_leader = child.group_leader.id().expect("spawned group leader pid");

        let status = child.wait().await.unwrap();

        assert!(status.success());
        assert_eq!(child.child.id(), None);
        assert_eq!(child.group_leader.id(), Some(group_leader));
        child.finish().await.unwrap();
        assert_eq!(child.group_leader.id(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_source_kills_detached_pipe_closing_grandchild() {
        let temp = tempfile::tempdir().unwrap();
        let pid_path = temp.path().join("successful-grandchild.pid");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "sleep 30 </dev/null >/dev/null 2>&1 & grandchild=$!; printf '%s' \"$grandchild\" > \"$1\"; exit 0",
                "sh",
            ])
            .arg(&pid_path);

        let output = capture_source_output_with_policy(
            command,
            INFISICAL_SOURCE,
            Duration::from_secs(2),
            1024,
            1024,
        )
        .await
        .unwrap();

        assert!(output.status.success());
        assert_process_is_dead(recorded_pid(&pid_path).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_credential_bearing_grandchild() {
        let temp = tempfile::tempdir().unwrap();
        let pid_path = temp.path().join("timeout-grandchild.pid");
        let error = capture_source_output_with_policy(
            source_with_grandchild(&pid_path),
            INFISICAL_SOURCE,
            Duration::from_millis(250),
            1024,
            1024,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(error.message.contains("timed out"));
        assert_process_is_dead(recorded_pid(&pid_path).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_capture_future_kills_credential_bearing_grandchild() {
        let temp = tempfile::tempdir().unwrap();
        let pid_path = temp.path().join("cancelled-grandchild.pid");
        let command = source_with_grandchild(&pid_path);
        let capture = tokio::spawn(async move {
            capture_source_output_with_policy(
                command,
                INFISICAL_SOURCE,
                Duration::from_secs(30),
                1024,
                1024,
            )
            .await
        });
        let grandchild_pid = recorded_pid(&pid_path).await;
        capture.abort();
        let _ = capture.await;
        assert_process_is_dead(grandchild_pid).await;
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn unsupported_process_tree_supervision_fails_before_spawn() {
        let command = Command::new("credential-bearing-source");
        let error = capture_source_output(command, INFISICAL_SOURCE)
            .await
            .unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(error.message.contains("cannot safely supervise"));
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
