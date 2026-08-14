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
use tokio::process::Command;
use url::Url;

const BACKEND_MEMBER: &str = "backend";
const POSTGRES_STATE: &str = "postgres";
const PREFLIGHT_SCRIPT: &str = "scripts/db_preflight.py";
const OUTPUT_LIMIT: usize = 64 * 1024;
const PREFLIGHT_TIMEOUT: Duration = Duration::from_mins(1);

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
    let manifest_root = manifest.parent().expect("workspace manifest has a parent");
    if canonical_directory(manifest_root, "workspace root")? != workspace_root {
        return Err(missing(
            "the workspace manifest does not belong to the explicit active repository",
        ));
    }
    let workspace = WorkspaceConfig::load(&manifest).map_err(|error| {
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
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    let settings = RunnerSettings::production();
    Box::pin(async move { run_with_settings(argv, database_url, backend_root, &settings).await })
}

struct RunnerSettings {
    timeout: Duration,
    output_limit: usize,
    environment: Vec<(OsString, OsString)>,
}

impl RunnerSettings {
    fn production() -> Self {
        Self {
            timeout: PREFLIGHT_TIMEOUT,
            output_limit: OUTPUT_LIMIT,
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
    settings: &'a RunnerSettings,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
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
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (name, value) in &settings.environment {
            command.env(name, value);
        }

        let mut child = command.spawn().map_err(|error| {
            missing(format!(
                "could not start the locked database preflight runner: {}",
                redactor.redact(&error.to_string())
            ))
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| failed("the database preflight runner did not expose stdout", ""))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| failed("the database preflight runner did not expose stderr", ""))?;
        let execution = async {
            let (status, stdout, stderr) = tokio::try_join!(
                child.wait(),
                read_tail(stdout, settings.output_limit),
                read_tail(stderr, settings.output_limit),
            )?;
            Ok::<_, std::io::Error>((status, stdout, stderr))
        };
        let (status, stdout, stderr) =
            match tokio::time::timeout(settings.timeout, Box::pin(execution)).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => {
                    return Err(failed(
                        format!(
                            "the database preflight runner could not be observed: {}",
                            redactor.redact(&error.to_string())
                        ),
                        "",
                    ));
                }
                Err(_) => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Err(failed(
                        "the database preflight runner exceeded its 60 second bound",
                        "",
                    ));
                }
            };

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
                format!("database preflight exited with {status}; {detail}"),
                &stderr,
            ));
        }

        let document = parsed.map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "database_preflight_unreadable",
            "database preflight exited successfully but emitted unreadable JSON",
        )
        .with_suggestion(
            "Run `scripts/db_preflight.py --mode quick --json` through the backend's locked uv project and inspect its stderr log.",
        )
    })?;
        let names = failing_checks(&document);
        if !document.ok || !names.is_empty() {
            return Err(failed(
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

fn failed(message: impl Into<String>, stderr: &str) -> RepoboxError {
    let mut message = message.into();
    if !stderr.is_empty() {
        message.push_str("; preflight log: ");
        message.push_str(stderr);
    }
    RepoboxError::new(ErrorKind::Runtime, "database_preflight_failed", message).with_suggestion(
        "Run `scripts/db_preflight.py --mode quick --json` through the backend's locked uv project and inspect its stderr log.",
    )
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
        fn new(stdout: &str, stderr: &str, exit: i32) -> Self {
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
                shell_quote(stdout),
                shell_quote(stderr),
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
                environment: vec![("PATH".into(), self.bin.as_os_str().to_owned())],
            }
        }

        async fn run(&self, argv: &[String]) -> Result<()> {
            let config = resolve(&self.repository)?.expect("fixture config");
            run_with_settings(
                argv,
                &Url::parse("postgresql://app:secret@db.example/xata").unwrap(),
                &config.backend_root,
                &self.settings(),
            )
            .await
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
    branch: { provider: xata, database: fixture, base_branch: preprod }
    preflight: [python, scripts/db_preflight.py, --mode, quick]
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
"
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn pass_document() -> &'static str {
        r#"{"ok":true,"checks":[{"name":"role_rls","ok":true,"skipped":false}]}"#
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
