//! Workspace-owned database preflight execution.
//!
//! This boundary deliberately accepts only the Neura backend member and
//! its committed script. It never searches from the process cwd, substitutes
//! a sibling checkout, or lets a manifest choose an interpreter/runtime.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use repobox_core::redaction::SecretRedactor;
use repobox_core::workspace::{WORKSPACE_FILE_NAME, WorkspaceConfig};
use repobox_core::{ErrorKind, RepoboxError, Result};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use url::Url;

use crate::environment::OperationCancellation;

const BACKEND_MEMBER: &str = "backend";
const POSTGRES_STATE: &str = "postgres";
const PREFLIGHT_SCRIPT: &str = "scripts/db_preflight.py";
const OUTPUT_LIMIT: usize = 64 * 1024;
const PREFLIGHT_TIMEOUT: Duration = Duration::from_mins(1);
const PREFLIGHT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
// `scripts/db_preflight.py::_run` emits each of these in both full and quick
// mode. The configured argv below preserves its default role guard, so the
// two role checks are mandatory too.
const EXPECTED_QUICK_CHECKS: &[&str] = &[
    "server_version",
    "extensions",
    "pgvector",
    "pgcrypto",
    "connection_headroom",
    "advisory_lock_session",
    "session_gucs",
    "prepared_statements",
    "role_rls",
    "role_grants",
];

#[derive(Clone, Debug)]
pub struct PreflightConfig {
    pub argv: Vec<String>,
    pub backend_root: PathBuf,
}

/// Resolve a configured hook only from the explicit active repository.
///
/// An empty hook is intentionally skipped. An absent manifest or any
/// workspace/backend/artifact mismatch fails closed.
pub fn resolve(repository: &Path) -> Result<Option<PreflightConfig>> {
    let manifest = repository.join(WORKSPACE_FILE_NAME);
    if !manifest.is_file() {
        return Err(missing(format!(
            "the explicit active repository has no {WORKSPACE_FILE_NAME}"
        )));
    }
    let workspace_root = canonical_directory(repository, "active repository")?;
    let canonical_manifest = manifest.canonicalize().map_err(|error| {
        missing(format!(
            "could not resolve the active repository workspace manifest: {error}"
        ))
    })?;
    if canonical_manifest != workspace_root.join(WORKSPACE_FILE_NAME) {
        return Err(missing(
            "the workspace manifest escapes the explicit active repository",
        ));
    }
    let workspace = WorkspaceConfig::load(&canonical_manifest).map_err(|error| {
        missing(format!(
            "the active repository workspace manifest could not be loaded: {}",
            error.message
        ))
    })?;
    let Some(state) = workspace.state.get(POSTGRES_STATE) else {
        return Ok(None);
    };
    if state.preflight.is_empty() {
        return Ok(None);
    }

    let mut backends = workspace
        .members
        .iter()
        .filter(|member| member.name == BACKEND_MEMBER);
    let backend = backends
        .next()
        .ok_or_else(|| missing("the workspace does not declare exactly one `backend` member"))?;
    if backends.next().is_some() {
        return Err(missing(
            "the workspace declares more than one `backend` member",
        ));
    }
    if backend.path.is_absolute()
        || backend
            .path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return Err(missing(
            "the workspace backend member escapes the active workspace root",
        ));
    }
    let backend_root = canonical_directory(&workspace_root.join(&backend.path), "backend member")?;
    if !backend_root.starts_with(&workspace_root) {
        return Err(missing(
            "the canonical backend member escapes the active workspace root",
        ));
    }
    require_backend_artifacts(&backend_root)?;
    validate_argv(&state.preflight, &backend_root)?;
    Ok(Some(PreflightConfig {
        argv: state.preflight.clone(),
        backend_root,
    }))
}

pub fn run_preflight<'a>(
    argv: &'a [String],
    database_url: &'a Url,
    backend_root: &'a Path,
    cancellation: &'a OperationCancellation,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    let settings = RunnerSettings::production();
    Box::pin(async move {
        run_with_settings(argv, database_url, backend_root, cancellation, &settings).await
    })
}

struct RunnerSettings {
    timeout: Duration,
    output_limit: usize,
    cleanup_timeout: Duration,
    environment: Vec<(OsString, OsString)>,
}

impl RunnerSettings {
    fn production() -> Self {
        Self {
            timeout: PREFLIGHT_TIMEOUT,
            output_limit: OUTPUT_LIMIT,
            cleanup_timeout: PREFLIGHT_CLEANUP_TIMEOUT,
            environment: ["PATH", "HOME", "XDG_CACHE_HOME", "UV_CACHE_DIR"]
                .into_iter()
                .filter_map(|name| std::env::var_os(name).map(|value| (name.into(), value)))
                .collect(),
        }
    }

    fn path(&self) -> Option<&std::ffi::OsStr> {
        self.environment
            .iter()
            .find(|(name, _)| name == "PATH")
            .map(|(_, value)| value.as_os_str())
    }
}

fn run_with_settings<'a>(
    argv: &'a [String],
    database_url: &'a Url,
    backend_root: &'a Path,
    cancellation: &'a OperationCancellation,
    settings: &'a RunnerSettings,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        cancellation.check()?;
        let backend_root = canonical_directory(backend_root, "backend member")?;
        require_backend_artifacts(&backend_root)?;
        validate_argv(argv, &backend_root)?;
        let uv = require_uv(settings.path())?;

        let mut redactor = SecretRedactor::default();
        redactor.add(database_url.as_str());
        if let Some(password) = database_url.password() {
            redactor.add(password);
        }

        let mut command = Command::new(uv);
        command
            .args(["run", "--locked", "--project"])
            .arg(&backend_root)
            .args(argv)
            .arg("--json")
            .current_dir(&backend_root)
            .env_clear()
            .env("DATABASE_URL", database_url.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in &settings.environment {
            command.env(name, value);
        }

        let mut child = PreflightChild::spawn(command).map_err(|error| {
            missing(format!(
                "could not start the locked database preflight runner: {}",
                redactor.redact(&error.to_string())
            ))
        })?;
        let Some(stdout) = child.child.stdout.take() else {
            let outcome = Err(failed(
                &redactor,
                "the database preflight runner did not expose stdout",
                "",
            ));
            let cleanup = child.terminate_and_reap(settings.cleanup_timeout).await;
            return finish_cleanup(outcome, cleanup);
        };
        let Some(stderr) = child.child.stderr.take() else {
            let outcome = Err(failed(
                &redactor,
                "the database preflight runner did not expose stderr",
                "",
            ));
            let cleanup = child.terminate_and_reap(settings.cleanup_timeout).await;
            return finish_cleanup(outcome, cleanup);
        };
        let execution = async {
            let (status, stdout, stderr) = tokio::try_join!(
                child.child.wait(),
                read_tail(stdout, settings.output_limit),
                read_tail(stderr, settings.output_limit),
            )?;
            Ok::<_, std::io::Error>((status, stdout, stderr))
        };
        let outcome = tokio::select! {
            result = tokio::time::timeout(settings.timeout, Box::pin(execution)) => match result {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(error)) => Err(failed(
                    &redactor,
                    format!(
                        "the database preflight runner could not be observed: {}",
                        redactor.redact(&error.to_string())
                    ),
                    "",
                )),
                Err(_) => Err(failed(
                    &redactor,
                    "the database preflight runner exceeded its 60 second bound",
                    "",
                )),
            },
            () = cancellation.cancelled() => {
                Err(cancellation
                    .check()
                    .expect_err("cancelled() implies check() fails"))
            }
        };
        let cleanup = child.terminate_and_reap(settings.cleanup_timeout).await;
        let (status, stdout, stderr) = finish_cleanup(outcome, cleanup)?;

        let stderr = redactor.redact(String::from_utf8_lossy(&stderr).trim());
        let parsed = serde_json::from_slice::<PreflightDocument>(&stdout);
        if !status.success() {
            let names = parsed.as_ref().map(failing_checks).unwrap_or_default();
            let detail = if names.is_empty() {
                "no failing check names were emitted".to_owned()
            } else {
                format!("failing checks: {}", names.join(", "))
            };
            return Err(failed(
                &redactor,
                format!("database preflight exited with {status}; {detail}"),
                &stderr,
            ));
        }

        let document = parsed.map_err(|_| unreadable())?;
        if document.checks.is_empty() {
            return Err(unreadable());
        }
        let names = failing_checks(&document);
        if !document.ok || !names.is_empty() {
            return Err(failed(
                &redactor,
                if names.is_empty() {
                    "database preflight JSON reported a refusal without check names".to_owned()
                } else {
                    format!(
                        "database preflight refused the branch; failing checks: {}",
                        names.join(", ")
                    )
                },
                &stderr,
            ));
        }
        let missing_checks = EXPECTED_QUICK_CHECKS
            .iter()
            .filter(|expected| !document.checks.iter().any(|check| check.name == **expected))
            .copied()
            .collect::<Vec<_>>();
        if !missing_checks.is_empty() {
            return Err(unreadable_with_detail(format!(
                "database preflight omitted required quick-mode checks: {}",
                missing_checks.join(", ")
            )));
        }
        Ok(())
    })
}

#[derive(Debug, Deserialize)]
struct PreflightDocument {
    ok: bool,
    checks: Vec<PreflightCheck>,
}

#[derive(Debug, Deserialize)]
struct PreflightCheck {
    name: String,
    ok: bool,
    #[serde(default)]
    skipped: bool,
}

fn failing_checks(document: &PreflightDocument) -> Vec<String> {
    document
        .checks
        .iter()
        .filter(|check| !check.ok && !check.skipped)
        .map(|check| check.name.clone())
        .collect()
}

fn validate_argv(argv: &[String], backend_root: &Path) -> Result<()> {
    let expected = ["python", PREFLIGHT_SCRIPT, "--mode", "quick"];
    if argv.len() < expected.len()
        || !argv
            .iter()
            .take(expected.len())
            .map(String::as_str)
            .eq(expected)
    {
        return Err(missing(format!(
            "the configured preflight must target `{}` through `python` with `--mode quick`",
            backend_root.join(PREFLIGHT_SCRIPT).display()
        )));
    }
    if argv.iter().skip(4).any(|argument| {
        argument == "--mode"
            || argument.starts_with("--mode=")
            || argument == "--database-url"
            || argument.starts_with("--database-url=")
            || argument == "--skip-role-check"
            || argument == "--json"
            || Path::new(argument)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("py"))
    }) {
        return Err(missing(
            "the configured preflight contains an alternate script, credential, JSON, mode, or role-bypass argument",
        ));
    }
    Ok(())
}

fn require_backend_artifacts(root: &Path) -> Result<()> {
    for relative in [PREFLIGHT_SCRIPT, "pyproject.toml", "uv.lock"] {
        let path = root.join(relative);
        if !path.is_file() {
            return Err(missing(format!(
                "the workspace backend is missing required preflight artifact {}",
                path.display()
            )));
        }
        let canonical = path.canonicalize().map_err(|error| {
            missing(format!(
                "could not resolve required preflight artifact {}: {error}",
                path.display()
            ))
        })?;
        if canonical != path || !canonical.starts_with(root) {
            return Err(missing(format!(
                "required preflight artifact {} escapes the backend root",
                path.display()
            )));
        }
    }
    Ok(())
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf> {
    let canonical = path.canonicalize().map_err(|error| {
        missing(format!(
            "could not resolve {label} {}: {error}",
            path.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(missing(format!(
            "{label} {} is not a directory",
            path.display()
        )));
    }
    Ok(canonical)
}

fn require_uv(path: Option<&std::ffi::OsStr>) -> Result<PathBuf> {
    let path = path.ok_or_else(|| missing("the locked `uv` runner is unavailable"))?;
    std::env::split_paths(path)
        .map(|directory| directory.join("uv"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| missing("the locked `uv` runner is unavailable"))
}

fn missing(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(ErrorKind::NotFound, "database_preflight_missing", message)
        .with_suggestion(
            "Restore the active workspace backend's scripts/db_preflight.py, pyproject.toml, uv.lock, and uv runner before retrying.",
        )
}

fn unreadable() -> RepoboxError {
    unreadable_with_detail("database preflight exited successfully but emitted unreadable JSON")
}

fn unreadable_with_detail(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "database_preflight_unreadable",
        message,
    )
    .with_suggestion(
        "Run `scripts/db_preflight.py --mode quick --json` through the backend's locked uv project and inspect its stderr log.",
    )
}

fn failed(redactor: &SecretRedactor, message: impl Into<String>, stderr: &str) -> RepoboxError {
    let mut message = message.into();
    if !stderr.is_empty() {
        message.push_str("; preflight log: ");
        message.push_str(stderr);
    }
    RepoboxError::new(
        ErrorKind::Runtime,
        "database_preflight_failed",
        redactor.redact(&message),
    )
    .with_suggestion(
        "Run `scripts/db_preflight.py --mode quick --json` through the backend's locked uv project and inspect its stderr log.",
    )
}

fn finish_cleanup<T>(outcome: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (outcome, cleanup) {
        (outcome, Ok(())) => outcome,
        (Err(error), Err(cleanup_error)) if error.code == "operation_interrupted" => {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "operation_interrupted_cleanup_incomplete",
                format!(
                    "the database preflight was interrupted but cleanup could not be proven: {}",
                    cleanup_error.message
                ),
            )
            .with_suggestion(
                "Inspect the named process group before resuming the exact durable job.",
            ))
        }
        (_, Err(cleanup_error)) => Err(cleanup_error),
    }
}

struct PreflightChild {
    child: Child,
    #[cfg(unix)]
    group_leader: Child,
    #[cfg(unix)]
    process_group: Option<nix::unistd::Pid>,
    active: bool,
}

impl PreflightChild {
    #[cfg(unix)]
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        // Keep a dedicated group leader alive until cleanup completes. `uv`
        // may exit before a descendant that still owns the credential and
        // output pipes; the sentinel prevents its process-group ID being reused.
        let mut leader_command = Command::new("/bin/sleep");
        leader_command
            .env_clear()
            .arg("2147483647")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let mut group_leader = leader_command.spawn()?;
        let Some(process_group) = group_leader
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw)
        else {
            let _ = group_leader.start_kill();
            return Err(std::io::Error::other(
                "could not establish a database-preflight process group",
            ));
        };
        command
            .kill_on_drop(true)
            .process_group(process_group.as_raw());
        let child = command.spawn().inspect_err(|_| {
            let _ = nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL);
            let _ = group_leader.start_kill();
        })?;
        Ok(Self {
            child,
            group_leader,
            process_group: Some(process_group),
            active: true,
        })
    }

    #[cfg(not(unix))]
    fn spawn(_command: Command) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "database-preflight process-tree supervision is unavailable",
        ))
    }

    async fn terminate_and_reap(&mut self, timeout: Duration) -> Result<()> {
        #[cfg(unix)]
        if let Some(process_group) = self.process_group {
            match nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(error) => {
                    return Err(preflight_cleanup_error(
                        process_group.as_raw(),
                        &error.to_string(),
                    ));
                }
            }
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => self.child.start_kill().map_err(|error| {
                preflight_cleanup_error(child_process_id(&self.child), &error.to_string())
            })?,
            Err(error) => {
                return Err(preflight_cleanup_error(
                    child_process_id(&self.child),
                    &error.to_string(),
                ));
            }
        }
        tokio::time::timeout(timeout, self.child.wait())
            .await
            .map_err(|_| {
                preflight_cleanup_error(child_process_id(&self.child), "bounded reap timed out")
            })?
            .map_err(|error| {
                preflight_cleanup_error(child_process_id(&self.child), &error.to_string())
            })?;
        #[cfg(unix)]
        {
            match self.group_leader.start_kill() {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
                Err(error) => {
                    return Err(preflight_cleanup_error(
                        self.process_group.map_or(0, nix::unistd::Pid::as_raw),
                        &error.to_string(),
                    ));
                }
            }
            tokio::time::timeout(timeout, self.group_leader.wait())
                .await
                .map_err(|_| {
                    preflight_cleanup_error(
                        self.process_group.map_or(0, nix::unistd::Pid::as_raw),
                        "sentinel reap timed out",
                    )
                })?
                .map_err(|error| {
                    preflight_cleanup_error(
                        self.process_group.map_or(0, nix::unistd::Pid::as_raw),
                        &error.to_string(),
                    )
                })?;
            self.process_group = None;
        }
        self.active = false;
        Ok(())
    }
}

impl Drop for PreflightChild {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(unix)]
        if let Some(process_group) = self.process_group {
            let _ = nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL);
            let _ = self.group_leader.start_kill();
        }
        let _ = self.child.start_kill();
    }
}

fn child_process_id(child: &Child) -> i32 {
    child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .unwrap_or(0)
}

fn preflight_cleanup_error(group: i32, detail: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "database_preflight_failed",
        format!("database-preflight process group {group} may remain: {detail}"),
    )
    .with_suggestion("Inspect the named process group before retrying credential handoff.")
}

async fn read_tail<R>(mut reader: R, limit: usize) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut retained = VecDeque::with_capacity(limit);
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            return Ok(retained.into_iter().collect());
        }
        for byte in &chunk[..count] {
            if retained.len() == limit {
                retained.pop_front();
            }
            retained.push_back(*byte);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const ARGV: [&str; 4] = ["python", PREFLIGHT_SCRIPT, "--mode", "quick"];

    struct Fixture {
        temp: tempfile::TempDir,
        repository: PathBuf,
        backend: PathBuf,
        bin: PathBuf,
        cwd_record: PathBuf,
        argv_record: PathBuf,
        started_record: PathBuf,
    }

    impl Fixture {
        fn new(stdout: impl AsRef<str>, stderr: impl AsRef<str>, exit: i32) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let repository = temp.path().join("workspace");
            let backend = repository.join("backend");
            let bin = temp.path().join("bin");
            fs::create_dir_all(backend.join("scripts")).unwrap();
            fs::create_dir_all(&bin).unwrap();
            fs::write(backend.join(PREFLIGHT_SCRIPT), "# fixture\n").unwrap();
            fs::write(
                backend.join("pyproject.toml"),
                "[project]\nname='fixture'\n",
            )
            .unwrap();
            fs::write(backend.join("uv.lock"), "version = 1\n").unwrap();
            fs::write(repository.join(WORKSPACE_FILE_NAME), manifest()).unwrap();
            let cwd_record = temp.path().join("cwd");
            let argv_record = temp.path().join("argv");
            let started_record = temp.path().join("started");
            let runner = format!(
                "#!/bin/sh\npwd > '{}'\nprintf '%s\\n' \"$@\" > '{}'\n: > '{}'\nprintf '%s' '{}'\nprintf '%s' '{}' >&2\nexit {}\n",
                cwd_record.display(),
                argv_record.display(),
                started_record.display(),
                shell_quote(stdout.as_ref()),
                shell_quote(stderr.as_ref()),
                exit,
            );
            let uv = bin.join("uv");
            fs::write(&uv, runner).unwrap();
            fs::set_permissions(&uv, fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                temp,
                repository,
                backend,
                bin,
                cwd_record,
                argv_record,
                started_record,
            }
        }

        fn settings(&self) -> RunnerSettings {
            RunnerSettings {
                timeout: Duration::from_secs(5),
                output_limit: OUTPUT_LIMIT,
                cleanup_timeout: Duration::from_secs(1),
                environment: vec![("PATH".into(), self.bin.as_os_str().to_owned())],
            }
        }

        async fn run(&self, argv: &[String]) -> Result<()> {
            self.run_with(argv, &OperationCancellation::default(), self.settings())
                .await
        }

        async fn run_with(
            &self,
            argv: &[String],
            cancellation: &OperationCancellation,
            settings: RunnerSettings,
        ) -> Result<()> {
            let config = resolve(&self.repository)?.expect("fixture config");
            run_with_settings(
                argv,
                &Url::parse("postgresql://app:secret@db.example/xata").unwrap(),
                &config.backend_root,
                cancellation,
                &settings,
            )
            .await
        }

        fn install_forking_runner(&self, pid_record: &Path) {
            let runner = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$$\" > '{}'\n/bin/sleep 30 &\nprintf '%s\\n' \"$!\" >> '{}'\nwait\n",
                pid_record.display(),
                pid_record.display(),
            );
            let uv = self.bin.join("uv");
            fs::write(&uv, runner).unwrap();
            fs::set_permissions(&uv, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn manifest() -> &'static str {
        r"version: 1
workspace: { id: 10000000-0000-4000-8000-000000000001, name: fixture }
members:
  - { name: backend, repo: abhirupghosh/platform, path: backend }
data: { base_environment: preprod }
bindings: {}
state:
  postgres:
    default_mode: branch
    branch:
      provider: xata
      organization: test-org
      project: test-project
      base_branch: preprod
      region: us-west-2
      instance_type: xata.small
      postgres_version: '18'
      replicas: 1
      runtime_role: pepper_app
    preflight: [python, scripts/db_preflight.py, --mode, quick]
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
"
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn pass_document() -> String {
        serde_json::json!({
            "ok": true,
            "checks": EXPECTED_QUICK_CHECKS
                .iter()
                .map(|name| serde_json::json!({"name": name, "ok": true, "skipped": false}))
                .collect::<Vec<_>>(),
        })
        .to_string()
    }

    fn shell_quote(value: &str) -> String {
        value.replace('\'', r"'\''")
    }

    #[tokio::test]
    async fn uses_explicit_workspace_backend_root_not_cwd() {
        let fixture = Fixture::new(pass_document(), "", 0);
        let decoy_cwd = fixture.temp.path().join("cwd-decoy/scripts");
        let decoy_sibling = fixture.temp.path().join("alternate/scripts");
        fs::create_dir_all(&decoy_cwd).unwrap();
        fs::create_dir_all(&decoy_sibling).unwrap();
        fs::write(decoy_cwd.join("db_preflight.py"), "decoy").unwrap();
        fs::write(decoy_sibling.join("db_preflight.py"), "decoy").unwrap();
        let alternate = decoy_sibling.parent().unwrap();
        fs::write(
            alternate.join("pyproject.toml"),
            "[project]\nname='decoy'\n",
        )
        .unwrap();
        fs::write(alternate.join("uv.lock"), "version = 1\n").unwrap();
        fs::write(
            alternate.join(WORKSPACE_FILE_NAME),
            manifest().replace("path: backend", "path: ."),
        )
        .unwrap();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(decoy_cwd.parent().unwrap()).unwrap();
        let result = fixture.run(&strings(&ARGV)).await;
        std::env::set_current_dir(original).unwrap();
        result.unwrap();
        assert_eq!(
            fs::read_to_string(&fixture.cwd_record).unwrap().trim(),
            fixture
                .backend
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
        );
        let recorded = fs::read_to_string(&fixture.argv_record).unwrap();
        let expected = format!(
            "run\n--locked\n--project\n{}\npython\n{}\n--mode\nquick\n--json\n",
            fixture.backend.canonicalize().unwrap().display(),
            PREFLIGHT_SCRIPT
        );
        assert_eq!(recorded, expected);
    }

    #[tokio::test]
    async fn requires_backend_script_and_locked_project_metadata() {
        let missing_manifest = Fixture::new(pass_document(), "", 0);
        fs::remove_file(missing_manifest.repository.join(WORKSPACE_FILE_NAME)).unwrap();
        assert_eq!(
            resolve(&missing_manifest.repository).unwrap_err().code,
            "database_preflight_missing"
        );
        assert!(!missing_manifest.started_record.exists());

        let escaping_manifest = Fixture::new(pass_document(), "", 0);
        let manifest_path = escaping_manifest.repository.join(WORKSPACE_FILE_NAME);
        fs::remove_file(&manifest_path).unwrap();
        let alternate_manifest = escaping_manifest
            .temp
            .path()
            .join("alternate-workspace.yml");
        fs::write(
            &alternate_manifest,
            manifest().replace(
                "    preflight: [python, scripts/db_preflight.py, --mode, quick]\n",
                "",
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(&alternate_manifest, &manifest_path).unwrap();
        assert_eq!(
            resolve(&escaping_manifest.repository).unwrap_err().code,
            "database_preflight_missing"
        );
        assert!(!escaping_manifest.started_record.exists());

        for invalid_manifest in [
            manifest().replace("name: backend", "name: api"),
            manifest().replace("path: backend", "path: missing-backend"),
            manifest().replace("path: backend", "path: ../alternate"),
        ] {
            let fixture = Fixture::new(pass_document(), "", 0);
            fs::write(
                fixture.repository.join(WORKSPACE_FILE_NAME),
                invalid_manifest,
            )
            .unwrap();
            assert_eq!(
                resolve(&fixture.repository).unwrap_err().code,
                "database_preflight_missing"
            );
            assert!(!fixture.started_record.exists());
        }

        for missing_artifact in [PREFLIGHT_SCRIPT, "pyproject.toml", "uv.lock"] {
            let fixture = Fixture::new(pass_document(), "", 0);
            fs::remove_file(fixture.backend.join(missing_artifact)).unwrap();
            let error = resolve(&fixture.repository).unwrap_err();
            assert_eq!(error.code, "database_preflight_missing");
            assert!(!fixture.started_record.exists());
        }

        let missing_runner = Fixture::new(pass_document(), "", 0);
        fs::remove_file(missing_runner.bin.join("uv")).unwrap();
        let error = missing_runner.run(&strings(&ARGV)).await.unwrap_err();
        assert_eq!(error.code, "database_preflight_missing");
        assert!(!missing_runner.started_record.exists());
    }

    #[tokio::test]
    async fn behavior_matrix_is_fail_closed() {
        let passing = Fixture::new(pass_document(), "", 0);
        passing.run(&strings(&ARGV)).await.unwrap();

        let refusing = Fixture::new(
            r#"{"ok":false,"checks":[{"name":"role_rls","ok":false}]}"#,
            "postgresql://app:secret@db.example/xata refused",
            1,
        );
        let refusal = refusing.run(&strings(&ARGV)).await.unwrap_err();
        assert_eq!(refusal.code, "database_preflight_failed");
        assert!(refusal.message.contains("role_rls"));
        assert!(!refusal.message.contains("secret"));

        let secret_url = "postgresql://app:secret@db.example/xata";
        let secret_name = Fixture::new(
            serde_json::json!({
                "ok": false,
                "checks": [{"name": secret_url, "ok": false}],
            })
            .to_string(),
            "",
            1,
        );
        let secret_error = secret_name.run(&strings(&ARGV)).await.unwrap_err();
        assert_eq!(secret_error.code, "database_preflight_failed");
        assert!(!secret_error.message.contains(secret_url));
        assert!(!secret_error.message.contains("secret"));

        let malformed = Fixture::new("not json", "", 0);
        assert_eq!(
            malformed.run(&strings(&ARGV)).await.unwrap_err().code,
            "database_preflight_unreadable"
        );

        let empty = Fixture::new("", "empty body", 2);
        assert_eq!(
            empty.run(&strings(&ARGV)).await.unwrap_err().code,
            "database_preflight_failed"
        );

        let empty_success = Fixture::new(r#"{"ok":true,"checks":[]}"#, "", 0);
        assert_eq!(
            empty_success.run(&strings(&ARGV)).await.unwrap_err().code,
            "database_preflight_unreadable"
        );

        let incomplete_success = Fixture::new(
            r#"{"ok":true,"checks":[{"name":"role_rls","ok":true}]}"#,
            "",
            0,
        );
        assert_eq!(
            incomplete_success
                .run(&strings(&ARGV))
                .await
                .unwrap_err()
                .code,
            "database_preflight_unreadable"
        );
    }

    async fn wait_for_pid_record(path: &Path) {
        for _ in 0..100 {
            if fs::read_to_string(path).is_ok_and(|pids| pids.lines().count() == 2) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("preflight runner did not record its process tree");
    }

    async fn assert_recorded_processes_reaped(path: &Path) {
        let pids = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|pid| pid.parse::<i32>().unwrap())
            .collect::<Vec<_>>();
        for _ in 0..100 {
            if pids.iter().all(|pid| {
                matches!(
                    nix::sys::signal::kill(nix::unistd::Pid::from_raw(*pid), None),
                    Err(nix::errno::Errno::ESRCH)
                )
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("database-preflight process group was not fully reaped");
    }

    #[tokio::test]
    async fn timeout_kills_and_reaps_complete_process_tree() {
        let fixture = Fixture::new(pass_document(), "", 0);
        let pid_record = fixture.temp.path().join("timeout-pids");
        fixture.install_forking_runner(&pid_record);
        let mut settings = fixture.settings();
        settings.timeout = Duration::from_millis(200);
        let error = fixture
            .run_with(&strings(&ARGV), &OperationCancellation::default(), settings)
            .await
            .unwrap_err();
        assert_eq!(error.code, "database_preflight_failed");
        wait_for_pid_record(&pid_record).await;
        assert_recorded_processes_reaped(&pid_record).await;
    }

    #[tokio::test]
    async fn cancellation_kills_and_reaps_complete_process_tree() {
        let fixture = Fixture::new(pass_document(), "", 0);
        let pid_record = fixture.temp.path().join("cancellation-pids");
        fixture.install_forking_runner(&pid_record);
        let cancellation = OperationCancellation::default();
        let trigger = cancellation.clone();
        let trigger_path = pid_record.clone();
        let cancel = tokio::spawn(async move {
            wait_for_pid_record(&trigger_path).await;
            trigger.cancel();
        });
        let error = fixture
            .run_with(&strings(&ARGV), &cancellation, fixture.settings())
            .await
            .unwrap_err();
        cancel.await.unwrap();
        assert_eq!(error.code, "operation_interrupted");
        assert_recorded_processes_reaped(&pid_record).await;
    }

    #[tokio::test]
    async fn dropping_future_kills_complete_process_tree() {
        let fixture = Fixture::new(pass_document(), "", 0);
        let pid_record = fixture.temp.path().join("dropped-future-pids");
        fixture.install_forking_runner(&pid_record);
        let cancellation = OperationCancellation::default();
        let argv = strings(&ARGV);
        let mut run = Box::pin(fixture.run_with(&argv, &cancellation, fixture.settings()));
        tokio::select! {
            result = &mut run => panic!("forking runner exited early: {result:?}"),
            () = wait_for_pid_record(&pid_record) => {}
        }
        drop(run);
        assert_recorded_processes_reaped(&pid_record).await;
    }

    #[tokio::test]
    async fn rejects_decoy_configured_script_before_child_creation() {
        let fixture = Fixture::new(pass_document(), "", 0);
        let decoy = fixture.temp.path().join("alternate/db_preflight.py");
        fs::create_dir_all(decoy.parent().unwrap()).unwrap();
        fs::write(&decoy, "decoy").unwrap();
        for argv in [
            vec!["python".to_owned(), decoy.display().to_string()],
            strings(&["python", "../alternate/db_preflight.py", "--mode", "quick"]),
        ] {
            let error = fixture.run(&argv).await.unwrap_err();
            assert_eq!(error.code, "database_preflight_missing");
            assert!(!fixture.started_record.exists());
        }
    }
}
