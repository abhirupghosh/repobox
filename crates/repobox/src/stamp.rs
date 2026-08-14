//! Provider-independent branch identity checks backed by the managed backend's
//! locked asyncpg environment.  The runner is intentionally a small boundary:
//! it never accepts an interpreter path, helper module, or libpq command.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use repobox_core::redaction::SecretRedactor;
use repobox_core::{ErrorKind, RepoboxError, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use url::Url;
use uuid::Uuid;

use crate::environment::OperationCancellation;

const RUNNER_TIMEOUT: Duration = Duration::from_secs(45);
const RUNNER_OUTPUT_LIMIT: usize = 64 * 1024;
const RUNNER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

pub trait StampRunner: Send + Sync {
    fn write<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn verify<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn runtime_role<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        role: &'a str,
        password: &'a str,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<Url>> + Send + 'a>>;
}

pub struct ManagedStampRunner;

pub static MANAGED_STAMP_RUNNER: ManagedStampRunner = ManagedStampRunner;

impl StampRunner for ManagedStampRunner {
    fn write<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(write_stamp(repository, direct_url, request, cancellation))
    }

    fn verify<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(verify_stamp(repository, direct_url, request, cancellation))
    }

    fn runtime_role<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        role: &'a str,
        password: &'a str,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<Url>> + Send + 'a>> {
        Box::pin(provision_runtime_role(
            repository,
            direct_url,
            request,
            role,
            password,
            cancellation,
        ))
    }
}

// Values arrive only through the explicit child environment.  This fixed
// program is deliberately supplied on stdin so the argv remains exactly the
// locked uv invocation below.
const ASYNCPG_PROGRAM: &str = r#"
import asyncio
import json
import os
import asyncpg

ROLE_QUERY = '''
SELECT rolsuper, rolbypassrls, rolcreaterole, rolcreatedb,
       rolreplication, rolcanlogin
FROM pg_roles WHERE rolname = $1
'''

def quote_identifier(value):
    if not value or '\x00' in value:
        raise RuntimeError('invalid role identifier')
    return '"' + value.replace('"', '""') + '"'

async def stamp(connection, request):
    await connection.execute('''
        CREATE TABLE IF NOT EXISTS public._repobox_identity (
            singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
            project_id text NOT NULL, environment text NOT NULL,
            provider text NOT NULL, organization text NOT NULL,
            database_name text NOT NULL, branch text NOT NULL,
            namespace text NOT NULL, source_branch text NOT NULL,
            created_at timestamptz NOT NULL DEFAULT now()
        )
    ''')
    await connection.execute('''
        INSERT INTO public._repobox_identity
          (singleton, project_id, environment, provider, organization,
           database_name, branch, namespace, source_branch)
        VALUES (true, $1, $2, $3, $4, $5, $6, $7, $8)
        ON CONFLICT (singleton) DO NOTHING
    ''', request['project_id'], request['environment'], request['provider'],
         request['organization'], request['database'], request['branch'],
         request['namespace'], request['source_branch'])
    return await verify(connection, request)

async def verify(connection, request):
    try:
        rows = await connection.fetch('''
            SELECT project_id, environment, provider, organization, database_name,
                   branch, namespace, source_branch
            FROM public._repobox_identity ORDER BY created_at DESC LIMIT 2
        ''')
    except asyncpg.UndefinedTableError:
        return {'status': 'missing'}
    if len(rows) != 1:
        return {'status': 'missing'}
    row = rows[0]
    actual = {
        'project_id': row['project_id'], 'environment': row['environment'],
        'provider': row['provider'], 'organization': row['organization'],
        'database': row['database_name'], 'branch': row['branch'],
        'namespace': row['namespace'], 'source_branch': row['source_branch'],
    }
    base_names = {'preprod', 'main', 'prod', request['base_branch']}
    if actual['source_branch'] in base_names or actual['branch'] in base_names:
        return {'status': 'refused_base_environment'}
    expected = {key: request[key] for key in actual}
    return {'status': 'matching' if actual == expected else 'mismatched'}

async def runtime_role(connection, role, password):
    row = await connection.fetchrow(ROLE_QUERY, role)
    if row is None:
        await connection.execute(f'CREATE ROLE {quote_identifier(role)} LOGIN')
        row = await connection.fetchrow(ROLE_QUERY, role)
    if row is None:
        raise RuntimeError('runtime role missing after create')
    if row['rolsuper'] or row['rolbypassrls'] or row['rolreplication']:
        raise RuntimeError('runtime role has elevated flags')
    quoted_password = await connection.fetchval('SELECT quote_literal($1::text)', password)
    await connection.execute(
        f'ALTER ROLE {quote_identifier(role)} WITH LOGIN NOCREATEDB NOCREATEROLE PASSWORD {quoted_password}'
    )
    row = await connection.fetchrow(ROLE_QUERY, role)
    if row is None or row['rolsuper'] or row['rolbypassrls'] or row['rolreplication'] or row['rolcreatedb'] or row['rolcreaterole'] or not row['rolcanlogin']:
        raise RuntimeError('runtime role failed post-check')
    return {'status': 'matching'}

async def main():
    request = json.loads(os.environ['REPOBOX_STAMP_REQUEST'])
    operation = os.environ['REPOBOX_STAMP_OPERATION']
    connection = await asyncpg.connect(dsn=os.environ['REPOBOX_STAMP_DATABASE_URL'], ssl=True, timeout=20)
    try:
        if operation == 'write':
            result = await stamp(connection, request)
        elif operation == 'verify':
            result = await verify(connection, request)
        elif operation == 'runtime_role':
            result = await verify(connection, request)
            if result['status'] == 'matching':
                result = await runtime_role(connection, os.environ['REPOBOX_STAMP_ROLE'], os.environ['REPOBOX_STAMP_PASSWORD'])
        else:
            raise RuntimeError('unknown identity stamp operation')
    finally:
        await connection.close()
    print(json.dumps(result, separators=(',', ':')))

asyncio.run(main())
"#;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StampRequest {
    pub project_id: Uuid,
    pub environment: String,
    pub provider: String,
    pub organization: String,
    pub database: String,
    pub branch: String,
    pub namespace: String,
    pub source_branch: String,
    pub base_branch: String,
}

impl StampRequest {
    #[must_use]
    pub fn json(&self) -> String {
        serde_json::to_string(self).expect("stamp request is serializable")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Write,
    Verify,
    RuntimeRole,
}

impl Operation {
    const fn env_value(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Verify => "verify",
            Self::RuntimeRole => "runtime_role",
        }
    }
}

#[derive(Debug, Deserialize)]
struct RunnerResponse {
    status: String,
}

pub async fn write_stamp(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    cancellation: &OperationCancellation,
) -> Result<()> {
    validate_request(request)?;
    let result = Box::pin(run(
        repository,
        direct_url,
        request,
        Operation::Write,
        None,
        cancellation,
    ))
    .await?;
    interpret_identity(result)
}

pub async fn verify_stamp(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    cancellation: &OperationCancellation,
) -> Result<()> {
    validate_request(request)?;
    let result = Box::pin(run(
        repository,
        direct_url,
        request,
        Operation::Verify,
        None,
        cancellation,
    ))
    .await?;
    interpret_identity(result)
}

fn interpret_identity(result: RunnerResponse) -> Result<()> {
    match result.status.as_str() {
        "matching" => Ok(()),
        "missing" => Err(stamp_error(
            "identity_stamp_missing",
            "the database branch has no single _repobox_identity stamp",
            "Do not hand off credentials. Recreate the sandbox branch from Repobox.",
        )),
        "mismatched" => Err(stamp_error(
            "identity_stamp_mismatch",
            "the database branch identity stamp does not match this Repobox environment",
            "Do not hand off credentials. Recreate the sandbox branch from Repobox.",
        )),
        "refused_base_environment" => Err(stamp_error(
            "identity_stamp_refused_base_environment",
            "the database identity stamp names a base environment",
            "Do not hand off credentials or run migrations against a base environment.",
        )),
        _ => Err(runner_protocol_error()),
    }
}

pub async fn provision_runtime_role(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    role: &str,
    password: &str,
    cancellation: &OperationCancellation,
) -> Result<Url> {
    validate_request(request)?;
    let result = Box::pin(run(
        repository,
        direct_url,
        request,
        Operation::RuntimeRole,
        Some((role, password)),
        cancellation,
    ))
    .await?;
    interpret_identity(result)?;
    runtime_url(direct_url, role, password)
}

fn validate_request(request: &StampRequest) -> Result<()> {
    let branch = request.branch.to_ascii_lowercase();
    let source = request.source_branch.to_ascii_lowercase();
    let configured = request.base_branch.to_ascii_lowercase();
    if ["preprod", "main", "prod", configured.as_str()]
        .into_iter()
        .any(|base| branch == base || source == base)
    {
        return Err(stamp_error(
            "identity_stamp_refused_base_environment",
            "the requested database identity names a base environment",
            "Do not stamp, hand off credentials, or run migrations against a base environment.",
        ));
    }
    Ok(())
}

fn stamp_error(code: &str, message: &str, suggestion: &str) -> RepoboxError {
    RepoboxError::new(ErrorKind::Conflict, code, message).with_suggestion(suggestion)
}

fn runner_protocol_error() -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "identity_stamp_runner_protocol_invalid",
        "the managed asyncpg identity-stamp runner returned an invalid response",
    )
    .with_suggestion("Inspect the backend uv environment and retry without exposing credentials.")
}

fn runtime_url(admin_url: &Url, role: &str, password: &str) -> Result<Url> {
    let mut url = admin_url.clone();
    url.set_username(role).map_err(|()| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "identity_stamp_runtime_url_invalid",
            "the runtime role cannot be encoded in the branch URL",
        )
    })?;
    url.set_password(Some(password)).map_err(|()| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "identity_stamp_runtime_url_invalid",
            "the runtime password cannot be encoded in the branch URL",
        )
    })?;
    Ok(url)
}

async fn run(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    operation: Operation,
    role_password: Option<(&str, &str)>,
    cancellation: &OperationCancellation,
) -> Result<RunnerResponse> {
    Box::pin(run_with_settings(
        repository,
        direct_url,
        request,
        operation,
        role_password,
        cancellation,
        &RunnerSettings::production(),
    ))
    .await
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
            timeout: RUNNER_TIMEOUT,
            output_limit: RUNNER_OUTPUT_LIMIT,
            cleanup_timeout: RUNNER_CLEANUP_TIMEOUT,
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

async fn run_with_settings(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    operation: Operation,
    role_password: Option<(&str, &str)>,
    cancellation: &OperationCancellation,
    settings: &RunnerSettings,
) -> Result<RunnerResponse> {
    cancellation.check()?;
    let root = backend_workspace_root(repository)?;
    require_uv(settings.path())?;
    let mut redactor = SecretRedactor::default();
    redactor.add(direct_url.as_str());
    if let Some(password) = direct_url.password() {
        redactor.add(password);
    }
    if let Some((_, password)) = role_password {
        redactor.add(password);
    }
    let command = runner_command(
        &root,
        direct_url,
        request,
        operation,
        role_password,
        &settings.environment,
    );
    let mut child =
        StampChild::spawn(command).map_err(|error| runner_spawn_error(&redactor, error))?;
    let result = async {
        let mut stdin = child.child.stdin.take().ok_or_else(runner_protocol_error)?;
        stdin
            .write_all(ASYNCPG_PROGRAM.as_bytes())
            .await
            .map_err(|error| runner_spawn_error(&redactor, error))?;
        stdin
            .shutdown()
            .await
            .map_err(|error| runner_spawn_error(&redactor, error))?;
        drop(stdin);
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or_else(runner_protocol_error)?;
        let stderr = child
            .child
            .stderr
            .take()
            .ok_or_else(runner_protocol_error)?;
        let (status, stdout, stderr) = tokio::try_join!(
            child.child.wait(),
            Box::pin(read_bounded(stdout, settings.output_limit)),
            Box::pin(read_bounded(stderr, settings.output_limit)),
        )?;
        if !status.success() {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "identity_stamp_runner_failed",
                redactor.redact(&format!("managed asyncpg runner exited with {status}: {}", String::from_utf8_lossy(&stderr).trim())),
            ).with_suggestion("Inspect the managed backend uv environment, then retry without exposing credentials."));
        }
        serde_json::from_slice::<RunnerResponse>(&stdout).map_err(|_| runner_protocol_error())
    };
    let outcome = tokio::select! {
        outcome = tokio::time::timeout(settings.timeout, result) => if let Ok(outcome) = outcome {
            outcome
        } else {
            Err(RepoboxError::new(ErrorKind::Runtime, "identity_stamp_runner_timeout", "the managed asyncpg identity-stamp runner timed out").with_suggestion("Inspect the branch health and retry."))
        },
        () = cancellation.cancelled() => {
            Err(cancellation
                .check()
                .expect_err("cancelled() implies check() fails"))
        }
    };
    let cleanup = child.terminate_and_reap(settings.cleanup_timeout).await;
    finish_runner_cleanup(outcome, cleanup)
}

fn finish_runner_cleanup(
    outcome: Result<RunnerResponse>,
    cleanup: Result<()>,
) -> Result<RunnerResponse> {
    match (outcome, cleanup) {
        (outcome, Ok(())) => outcome,
        (Err(error), Err(cleanup_error)) if error.code == "operation_interrupted" => {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "operation_interrupted_cleanup_incomplete",
                format!(
                    "the identity-stamp runner was interrupted but cleanup could not be proven: {}",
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

fn runner_command(
    root: &Path,
    direct_url: &Url,
    request: &StampRequest,
    operation: Operation,
    role_password: Option<(&str, &str)>,
    environment: &[(OsString, OsString)],
) -> Command {
    let mut command = Command::new("uv");
    command
        .args(["run", "--frozen", "--project"])
        .arg(root)
        .args(["--package", "neura-api", "python", "-"])
        .current_dir(root)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in environment {
        command.env(name, value);
    }
    command
        .env("REPOBOX_STAMP_DATABASE_URL", direct_url.as_str())
        .env("REPOBOX_STAMP_REQUEST", request.json())
        .env("REPOBOX_STAMP_OPERATION", operation.env_value());
    if let Some((role, password)) = role_password {
        command
            .env("REPOBOX_STAMP_ROLE", role)
            .env("REPOBOX_STAMP_PASSWORD", password);
    }
    command
}

fn backend_workspace_root(repository: &Path) -> Result<PathBuf> {
    let manifest = repobox_core::workspace::discover(repository).ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "identity_stamp_workspace_missing",
            "a workspace manifest is required to locate the managed backend asyncpg runtime",
        )
        .with_suggestion(
            "Run from a workspace containing repobox.workspace.yml and a backend member.",
        )
    })?;
    let workspace = repobox_core::workspace::WorkspaceConfig::load(&manifest)?;
    let parent = manifest.parent().expect("workspace manifest has parent");
    let candidates = workspace
        .members
        .iter()
        .map(|member| parent.join(&member.path))
        .filter(|root| {
            root.join("pyproject.toml").is_file()
                && root.join("uv.lock").is_file()
                && std::fs::read_to_string(root.join("apps/api/pyproject.toml"))
                    .is_ok_and(|package| package.contains("name = \"neura-api\""))
        })
        .collect::<Vec<_>>();
    let [root] = candidates.as_slice() else {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "identity_stamp_backend_member_missing",
            "the workspace must resolve exactly one member with the locked neura-api runtime",
        )
        .with_suggestion(
            "Declare one member containing pyproject.toml, uv.lock, and apps/api/pyproject.toml for neura-api.",
        ));
    };
    for path in [
        root.join("pyproject.toml"),
        root.join("uv.lock"),
        root.join("apps/api/pyproject.toml"),
    ] {
        if !path.is_file() {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "identity_stamp_backend_runtime_missing",
                format!(
                    "managed backend prerequisite is missing: {}",
                    path.display()
                ),
            )
            .with_suggestion(
                "Install the locked neura-api workspace before requesting branch credentials.",
            ));
        }
    }
    let package =
        std::fs::read_to_string(root.join("apps/api/pyproject.toml")).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "identity_stamp_backend_runtime_missing",
                error.to_string(),
            )
        })?;
    if !package.contains("name = \"neura-api\"") {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "identity_stamp_backend_runtime_missing",
            "the backend package is not neura-api",
        )
        .with_suggestion("Use the locked neura-api workspace for branch identity checks."));
    }
    Ok(root.clone())
}

fn require_uv(path: Option<&std::ffi::OsStr>) -> Result<()> {
    let path = path.ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "identity_stamp_uv_missing",
            "uv is unavailable before branch credential handoff",
        )
        .with_suggestion("Install uv and retry from the managed backend workspace.")
    })?;
    let candidate = std::env::split_paths(path)
        .map(|directory| directory.join("uv"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "identity_stamp_uv_missing",
                "uv is unavailable before branch credential handoff",
            )
            .with_suggestion("Install uv and retry from the managed backend workspace.")
        })?;
    let _ = candidate;
    Ok(())
}

async fn read_bounded<R>(mut reader: R, output_limit: usize) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            return Ok(bytes);
        }
        if bytes.len().saturating_add(count) > output_limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "identity stamp runner output exceeded its bound",
            ));
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
}

fn runner_spawn_error(redactor: &SecretRedactor, error: std::io::Error) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "identity_stamp_runner_spawn_failed",
        redactor.redact(&error.to_string()),
    )
    .with_suggestion("Install the locked backend runtime and retry without exposing credentials.")
}

struct StampChild {
    child: Child,
    #[cfg(unix)]
    group: Option<nix::unistd::Pid>,
}

impl StampChild {
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        command.kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn()?;
        #[cfg(unix)]
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw);
        Ok(Self {
            child,
            #[cfg(unix)]
            group,
        })
    }

    async fn terminate_and_reap(&mut self, timeout: Duration) -> Result<()> {
        #[cfg(unix)]
        if let Some(group) = self.group {
            match nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(error) => return Err(runner_cleanup_error(group.as_raw(), &error.to_string())),
            }
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => self.child.start_kill().map_err(|error| {
                runner_cleanup_error(child_process_id(&self.child), &error.to_string())
            })?,
            Err(error) => {
                return Err(runner_cleanup_error(
                    child_process_id(&self.child),
                    &error.to_string(),
                ));
            }
        }
        tokio::time::timeout(timeout, self.child.wait())
            .await
            .map_err(|_| {
                runner_cleanup_error(child_process_id(&self.child), "bounded reap timed out")
            })?
            .map_err(|error| {
                runner_cleanup_error(child_process_id(&self.child), &error.to_string())
            })?;
        #[cfg(unix)]
        if let Some(group) = self.group {
            let deadline = tokio::time::Instant::now() + timeout;
            while process_group_alive(group) {
                if tokio::time::Instant::now() >= deadline {
                    return Err(runner_cleanup_error(
                        group.as_raw(),
                        "process group remained alive after SIGKILL",
                    ));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn process_group_alive(group: nix::unistd::Pid) -> bool {
    !matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(-group.as_raw()), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

fn child_process_id(child: &Child) -> i32 {
    child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .unwrap_or(0)
}

fn runner_cleanup_error(group: i32, detail: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "identity_stamp_runner_cleanup_incomplete",
        format!("identity-stamp process group {group} may remain: {detail}"),
    )
    .with_suggestion("Inspect the named process group before retrying credential handoff.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn request() -> StampRequest {
        StampRequest {
            project_id: Uuid::nil(),
            environment: "feature".to_owned(),
            provider: "xata".to_owned(),
            organization: "org".to_owned(),
            database: "project".to_owned(),
            branch: "rbx-feature".to_owned(),
            namespace: "rbx-feature".to_owned(),
            source_branch: "feature".to_owned(),
            base_branch: "preprod".to_owned(),
        }
    }

    #[test]
    fn stamp_contract() {
        let program = ASYNCPG_PROGRAM;
        assert!(program.contains("import asyncpg"));
        assert!(program.contains("ssl=True"));
        assert!(program.contains("CREATE TABLE IF NOT EXISTS public._repobox_identity"));
        assert!(program.contains("ON CONFLICT (singleton) DO NOTHING"));
        assert!(program.contains("UndefinedTableError"));
        assert!(program.contains("refused_base_environment"));
        assert!(!program.contains("psql"));
        assert!(!program.contains("psycopg"));
    }

    #[cfg(unix)]
    fn runner_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(root.join("apps/api")).unwrap();
        std::fs::copy(
            "tests/fixtures/neura-workspace/repobox.workspace.yml",
            root.join("repobox.workspace.yml"),
        )
        .unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers=[]\n",
        )
        .unwrap();
        std::fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        std::fs::write(
            root.join("apps/api/pyproject.toml"),
            "[project]\nname = \"neura-api\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("asyncpg.py"),
            r#"import json
import os
from pathlib import Path

class UndefinedTableError(Exception):
    pass

MODE = Path(os.environ.get("UV_CACHE_DIR", "role-safe")).name
LOG = Path(os.environ["HOME"]) / f"role-calls-{MODE}"

def record(value):
    with LOG.open("a", encoding="utf-8") as stream:
        stream.write(value + "\n")

def role_row():
    elevated = MODE.removeprefix("role-")
    return {
        "rolsuper": elevated == "rolsuper",
        "rolbypassrls": elevated == "rolbypassrls",
        "rolreplication": elevated == "rolreplication",
        "rolcreatedb": False,
        "rolcreaterole": False,
        "rolcanlogin": True,
    }

class Connection:
    def __init__(self):
        self.role_reads = 0

    async def fetch(self, query):
        record("identity:read")
        request = json.loads(os.environ["REPOBOX_STAMP_REQUEST"])
        return [{
            "project_id": request["project_id"],
            "environment": request["environment"],
            "provider": request["provider"],
            "organization": request["organization"],
            "database_name": request["database"],
            "branch": request["branch"],
            "namespace": request["namespace"],
            "source_branch": request["source_branch"],
        }]

    async def fetchrow(self, query, role):
        self.role_reads += 1
        record("role:precheck" if self.role_reads == 1 else "role:postcheck")
        return role_row()

    async def fetchval(self, query, password):
        record("password:quote")
        return "'redacted-runtime-password'"

    async def execute(self, query, *args):
        if query.startswith("ALTER ROLE"):
            record("role:alter:LOGIN NOCREATEDB NOCREATEROLE PASSWORD")
        elif query.startswith("CREATE ROLE"):
            record("role:create:LOGIN")
        return "OK"

    async def close(self):
        record("connection:close")

async def connect(*, dsn, ssl, timeout):
    record(f"connect:ssl={ssl}")
    return Connection()
"#,
        )
        .unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let uv = bin.join("uv");
        std::fs::write(
            &uv,
            r#"#!/bin/sh
set -eu
[ "$1" = run ] && [ "$2" = --frozen ] && [ "$3" = --project ]
[ "$5" = --package ] && [ "$6" = neura-api ] && [ "$7" = python ] && [ "$8" = - ]
[ -z "${REPOBOX_FORBIDDEN_PARENT+x}" ]
mode=$(basename "${UV_CACHE_DIR:-success}")
case "$mode" in role-*) exec /usr/bin/python3 - ;; esac
program=$(cat)
printf '%s' "$program" | grep -q 'import asyncpg'
printf '%s' "$program" | grep -q 'ssl=True'
case "$mode" in
  success) printf '%s\n' '{"status":"matching"}' ;;
  overflow) head -c 4096 /dev/zero | tr '\000' x ;;
  fail-import) printf '%s\n' "ModuleNotFoundError: admin-secret runtime-secret" >&2; exit 7 ;;
  hang)
    printf '%s %s\n' "$$" "" > "$HOME/runner-pids"
    sleep 300 & child=$!
    printf '%s %s\n' "$$" "$child" > "$HOME/runner-pids"
    wait "$child"
    ;;
  *) exit 9 ;;
esac
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&uv).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&uv, permissions).unwrap();
        (temp, root, bin)
    }

    fn test_settings(temp: &Path, bin: &Path, mode: &str) -> RunnerSettings {
        let mode_path = temp.join(mode);
        let path = std::env::join_paths([bin, Path::new("/bin")]).unwrap();
        RunnerSettings {
            timeout: Duration::from_secs(2),
            output_limit: 1024,
            cleanup_timeout: Duration::from_secs(1),
            environment: vec![
                ("PATH".into(), path),
                ("HOME".into(), temp.as_os_str().to_owned()),
                ("UV_CACHE_DIR".into(), mode_path.into_os_string()),
            ],
        }
    }

    #[cfg(unix)]
    async fn assert_recorded_processes_reaped(path: &Path) {
        for _ in 0..100 {
            if let Ok(pids) = std::fs::read_to_string(path) {
                let all_gone = pids.split_whitespace().all(|pid| {
                    let pid = pid.parse::<i32>().unwrap();
                    matches!(
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                        Err(nix::errno::Errno::ESRCH)
                    )
                });
                if all_gone {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("runner process group was not fully reaped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn production_runner_contract_is_fail_closed() {
        assert_eq!(RUNNER_TIMEOUT, Duration::from_secs(45));
        assert_eq!(RUNNER_OUTPUT_LIMIT, 64 * 1024);
        assert!(ASYNCPG_PROGRAM.contains("import asyncpg"));
        assert!(ASYNCPG_PROGRAM.contains("ssl=True"));
        assert!(ASYNCPG_PROGRAM.contains("NOCREATEDB NOCREATEROLE PASSWORD"));
        assert!(!ASYNCPG_PROGRAM.contains("NOSUPERUSER"));
        assert!(!ASYNCPG_PROGRAM.contains("NOBYPASSRLS"));
        assert!(!ASYNCPG_PROGRAM.contains("NOREPLICATION"));
        for forbidden in ["psql", "libpq", "psycopg", "psycopg2", "pg8000"] {
            assert!(!ASYNCPG_PROGRAM.contains(forbidden));
        }
        assert_eq!(Operation::Write.env_value(), "write");
        let (temp, root, bin) = runner_fixture();
        let secret_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();
        let success = test_settings(temp.path(), &bin, "success");
        let command = runner_command(
            Path::new("/managed/backend"),
            &secret_url,
            &request(),
            Operation::RuntimeRole,
            Some(("runtime_role", "runtime-password")),
            &success.environment,
        );
        let command = command.as_std();
        assert_eq!(command.get_program(), "uv");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "run",
                "--frozen",
                "--project",
                "/managed/backend",
                "--package",
                "neura-api",
                "python",
                "-",
            ]
        );
        let env = command
            .get_envs()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect::<Vec<_>>();
        assert!(
            env.iter()
                .any(|(key, _)| *key == "REPOBOX_STAMP_DATABASE_URL")
        );
        assert!(env.iter().any(|(key, _)| *key == "REPOBOX_STAMP_PASSWORD"));
        assert!(env.iter().all(|(key, _)| matches!(
            key.to_str(),
            Some(
                "PATH"
                    | "HOME"
                    | "XDG_CACHE_HOME"
                    | "UV_CACHE_DIR"
                    | "REPOBOX_STAMP_DATABASE_URL"
                    | "REPOBOX_STAMP_REQUEST"
                    | "REPOBOX_STAMP_OPERATION"
                    | "REPOBOX_STAMP_ROLE"
                    | "REPOBOX_STAMP_PASSWORD"
            )
        )));
        assert!(command.get_args().all(|arg| {
            let arg = arg.to_string_lossy();
            !arg.contains("runtime-password") && !arg.contains("secret")
        }));
        assert!(backend_workspace_root(Path::new("/definitely/missing")).is_err());
        assert!(
            runtime_url(
                &Url::parse("postgresql://xata:admin@db.example/xata").unwrap(),
                "role",
                "password"
            )
            .unwrap()
            .as_str()
            .contains("role:password")
        );

        // The real production subprocess path validates argv, its fixed stdin,
        // and the empty-then-allowlisted environment inside the fake uv binary.
        let response = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &success,
        )
        .await
        .unwrap();
        assert_eq!(response.status, "matching");

        let overflow = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "overflow"),
        )
        .await
        .unwrap_err();
        assert!(overflow.message.contains("output exceeded"));

        let import_error = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "fail-import"),
        )
        .await
        .unwrap_err();
        assert_eq!(import_error.code, "identity_stamp_runner_failed");
        assert!(!import_error.message.contains("admin-secret"));
        assert!(!import_error.message.contains("runtime-secret"));

        let timeout = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &RunnerSettings {
                timeout: Duration::from_millis(150),
                ..test_settings(temp.path(), &bin, "hang")
            },
        )
        .await
        .unwrap_err();
        assert_eq!(timeout.code, "identity_stamp_runner_timeout");
        assert_recorded_processes_reaped(&temp.path().join("runner-pids")).await;
        std::fs::remove_file(temp.path().join("runner-pids")).unwrap();

        let cancellation = OperationCancellation::default();
        let cancel_signal = cancellation.clone();
        let cancel_path = temp.path().join("runner-pids");
        let cancel_task = tokio::spawn(async move {
            for _ in 0..100 {
                if cancel_path.is_file() {
                    cancel_signal.cancel();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("runner never started");
        });
        let cancelled = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &cancellation,
            &RunnerSettings {
                timeout: Duration::from_secs(5),
                ..test_settings(temp.path(), &bin, "hang")
            },
        )
        .await
        .unwrap_err();
        cancel_task.await.unwrap();
        assert_eq!(cancelled.code, "operation_interrupted");
        assert_recorded_processes_reaped(&temp.path().join("runner-pids")).await;

        let missing_uv = RunnerSettings {
            environment: vec![("PATH".into(), temp.path().join("missing").into_os_string())],
            ..test_settings(temp.path(), &bin, "success")
        };
        assert_eq!(
            run_with_settings(
                &root,
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &missing_uv,
            )
            .await
            .unwrap_err()
            .code,
            "identity_stamp_uv_missing"
        );
        assert!(
            run_with_settings(
                Path::new("/definitely/missing"),
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &success,
            )
            .await
            .is_err()
        );
        std::fs::remove_file(root.join("uv.lock")).unwrap();
        assert!(
            run_with_settings(
                &root,
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &success,
            )
            .await
            .is_err()
        );
        std::fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        std::fs::write(
            root.join("apps/api/pyproject.toml"),
            "[project]\nname = \"other\"\n",
        )
        .unwrap();
        assert!(
            run_with_settings(
                &root,
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &success,
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn base_environment_is_refused_before_runner_start() {
        let mut unsafe_request = request();
        unsafe_request.branch = "preprod".to_owned();
        assert_eq!(
            validate_request(&unsafe_request).unwrap_err().code,
            "identity_stamp_refused_base_environment"
        );
    }

    #[test]
    fn identity_outcomes_keep_stable_error_codes() {
        assert!(
            interpret_identity(RunnerResponse {
                status: "matching".to_owned(),
            })
            .is_ok()
        );
        for (status, code) in [
            ("missing", "identity_stamp_missing"),
            ("mismatched", "identity_stamp_mismatch"),
            (
                "refused_base_environment",
                "identity_stamp_refused_base_environment",
            ),
        ] {
            assert_eq!(
                interpret_identity(RunnerResponse {
                    status: status.to_owned(),
                })
                .unwrap_err()
                .code,
                code
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_role_sequence_is_provider_portable() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();
        let safe = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-safe"),
        )
        .await
        .unwrap();
        assert_eq!(safe.status, "matching");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("role-calls-role-safe"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "connect:ssl=True",
                "identity:read",
                "role:precheck",
                "password:quote",
                "role:alter:LOGIN NOCREATEDB NOCREATEROLE PASSWORD",
                "role:postcheck",
                "connection:close",
            ]
        );

        for elevated in ["rolsuper", "rolbypassrls", "rolreplication"] {
            let mode = format!("role-{elevated}");
            let error = run_with_settings(
                &root,
                &direct_url,
                &request(),
                Operation::RuntimeRole,
                Some(("pepper_app", "runtime-secret")),
                &OperationCancellation::default(),
                &test_settings(temp.path(), &bin, &mode),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, "identity_stamp_runner_failed");
            assert!(!error.message.contains("admin-secret"));
            assert!(!error.message.contains("runtime-secret"));
            let calls =
                std::fs::read_to_string(temp.path().join(format!("role-calls-{mode}"))).unwrap();
            assert_eq!(
                calls.lines().collect::<Vec<_>>(),
                [
                    "connect:ssl=True",
                    "identity:read",
                    "role:precheck",
                    "connection:close",
                ]
            );
            assert!(!calls.contains("password:quote"));
            assert!(!calls.contains("role:alter"));
            assert!(!calls.contains("role:postcheck"));
        }
    }
}
