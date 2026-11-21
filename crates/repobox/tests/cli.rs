#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use chrono::Utc;
use predicates::prelude::*;
use repobox_core::config::RepoboxConfig;
use repobox_core::identity::provider_branch_name;
use repobox_core::jobs::{JobKind, JobRecord, JobStatus, JobStore};
use repobox_core::paths::RepoboxPaths;
use repobox_core::state::{
    DatabaseBinding, EnvironmentRecord, EnvironmentStatus, ProjectState, StateStore,
};

fn fake_repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("compose.yaml"),
        "services:\n  db:\n    image: postgres:18\n  audit:\n    image: postgres:17\n  app:\n    image: node:24\n    depends_on: [db, audit]\n",
    )
    .unwrap();
    let binary_directory = directory.path().join("bin");
    fs::create_dir(&binary_directory).unwrap();
    let docker = binary_directory.join("docker");
    fs::write(
        &docker,
        r#"#!/bin/sh
if [ "$1" = "compose" ]; then
  printf '%s\n' "$*" >> "$PWD/docker-argv.log"
  if [ "${REPOBOX_TEST_REQUIRED_INTERPOLATION:-}" = "1" ]; then
    case " $* " in
      *" config --format json --no-interpolate "*)
        printf '%s\n' '{"name":"fixture","services":{"db":{"image":"postgres:18","environment":{"POSTGRES_DB":"app"}},"audit":{"image":"postgres:17","environment":{}},"app":{"image":"node:24","depends_on":{"db":{"condition":"service_started"},"audit":{"condition":"service_started"}},"environment":{"REQUIRED":"${REPOBOX_TEST_MISSING:?required for lifecycle}"}}}}'
        exit 0
        ;;
      *" config --format json "*)
        printf '%s\n' 'required variable REPOBOX_TEST_MISSING is missing a value' >&2
        exit 1
        ;;
    esac
  fi
  previous=""
  for argument in "$@"; do
    if [ "$previous" = "-f" ] && [ "$argument" = "-" ]; then
      if [ "${REPOBOX_TEST_REQUIRED_INTERPOLATION:-}" = "1" ]; then
        if ! grep -F '$${REPOBOX_TEST_MISSING:?required for lifecycle}' >/dev/null ; then
          printf '%s\n' 'transient Compose model did not escape unresolved interpolation' >&2
          exit 1
        fi
      else
        cat >/dev/null
      fi
      break
    fi
    previous="$argument"
  done
  printf '%s\n' '{"name":"fixture","services":{"db":{"image":"postgres:18","environment":{"POSTGRES_DB":"app"}},"audit":{"image":"postgres:17","environment":{}},"app":{"image":"node:24","depends_on":{"db":{"condition":"service_started"},"audit":{"condition":"service_started"}},"environment":{}}}}'
  exit 0
fi
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    directory
}

fn command(repository: &Path) -> Command {
    let mut command = Command::cargo_bin("repobox").unwrap();
    let path = format!(
        "{}:{}",
        repository.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    command.current_dir(repository).env("PATH", path);
    command
}

fn isolated_command(repository: &Path) -> Command {
    let mut command = command(repository);
    let home = repository.join(".test-home");
    command
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", repository.join(".test-xdg/config"))
        .env("XDG_STATE_HOME", repository.join(".test-xdg/state"))
        .env("XDG_CACHE_HOME", repository.join(".test-xdg/cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env_remove("PLANETSCALE_SERVICE_TOKEN_ID")
        .env_remove("PLANETSCALE_SERVICE_TOKEN");
    command
}

fn isolated_paths(repository: &Path) -> RepoboxPaths {
    #[cfg(target_os = "macos")]
    {
        let home = repository.join(".test-home");
        let support = home
            .join("Library/Application Support")
            .join("dev.abhirupghosh.repobox");
        return RepoboxPaths {
            config_dir: support.clone(),
            state_dir: support,
            cache_dir: home.join("Library/Caches").join("dev.abhirupghosh.repobox"),
        };
    }

    #[cfg(not(target_os = "macos"))]
    RepoboxPaths {
        config_dir: repository.join(".test-xdg/config/repobox"),
        state_dir: repository.join(".test-xdg/state/repobox"),
        cache_dir: repository.join(".test-xdg/cache/repobox"),
    }
}

fn repository_with_resumable_job(kind: JobKind) -> (tempfile::TempDir, JobRecord, PathBuf) {
    let repository = fake_repository();
    isolated_command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();

    let config = RepoboxConfig::load(&repository.path().join(".repobox.yml")).unwrap();
    let step = match kind {
        JobKind::EnvironmentCreate => "provision:db",
        JobKind::EnvironmentPull => "refresh:db",
        _ => panic!("fixture only supports resumable environment jobs"),
    };
    let mut job = JobRecord::new(kind, config.project.id, "feature/resume-contract", [step]);
    job.status = JobStatus::Degraded;
    let ledger = isolated_paths(repository.path()).jobs(config.project.id);
    JobStore::new(&ledger).append(&job).unwrap();
    (repository, job, ledger)
}

fn repository_with_old_deleted_pull(
    status: JobStatus,
) -> (tempfile::TempDir, JobRecord, PathBuf, PathBuf) {
    let repository = fake_repository();
    isolated_command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();
    let config = RepoboxConfig::load(&repository.path().join(".repobox.yml")).unwrap();
    let environment = "feature/run-guard";
    let canonical = provider_branch_name(config.project.id, environment).unwrap();
    let paths = isolated_paths(repository.path());
    let state_path = paths.state(config.project.id);
    let state_store = StateStore::new(&state_path);
    let mut state = ProjectState::new(config.project.id);
    let mut record = EnvironmentRecord::new(environment, &canonical);
    record.status = EnvironmentStatus::Degraded;
    state.environments.insert(environment.to_owned(), record);
    state_store.save(&state).unwrap();

    let mut pull = JobRecord::new(
        JobKind::EnvironmentPull,
        config.project.id,
        environment,
        ["refresh:db"],
    );
    pull.status = status;
    pull.steps[0].resource = serde_json::json!({
        "phase": "old_deleted",
        "organization": "acme",
        "database": "app",
        "base_branch": "main",
        "canonical": canonical,
        "staging": format!("{canonical}-next-test"),
    });
    let ledger = paths.jobs(config.project.id);
    JobStore::new(&ledger).append(&pull).unwrap();
    (repository, pull, state_path, ledger)
}

fn blocked_run_error_for_old_deleted_pull(status: JobStatus) -> (serde_json::Value, String) {
    let (repository, pull, state_path, ledger) = repository_with_old_deleted_pull(status);
    let state_before = fs::read(&state_path).unwrap();
    let ledger_before = fs::read(&ledger).unwrap();
    let marker = repository.path().join("runtime-mutated");
    let docker = repository.path().join("bin/docker");
    fs::write(
        &docker,
        "#!/bin/sh\n: > \"$REPOBOX_TEST_RUNTIME_MARKER\"\nexit 99\n",
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();

    let output = isolated_command(repository.path())
        .env("REPOBOX_TEST_RUNTIME_MARKER", &marker)
        .args([
            "run",
            "--environment",
            "feature/run-guard",
            "--yes",
            "--no-tui",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(5));
    assert!(output.stdout.is_empty());
    assert_eq!(fs::read(&state_path).unwrap(), state_before);
    assert_eq!(fs::read(&ledger).unwrap(), ledger_before);
    assert!(!marker.exists());
    (
        serde_json::from_slice(&output.stderr).unwrap(),
        pull.id.to_string(),
    )
}

#[test]
fn top_level_help_is_clean_and_complete() {
    Command::cargo_bin("repobox")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("repobox agent-context --json"))
        .stdout(predicate::str::contains("pull"))
        .stdout(predicate::str::contains("doctor"));
}

#[test]
fn json_version_uses_the_stable_envelope() {
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .args(["--json", "--version"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["command"], "version");
    assert_eq!(value["data"]["version"], env!("REPOBOX_VERSION"));
    assert!(
        env!("REPOBOX_VERSION").contains(env!("CARGO_PKG_VERSION")),
        "embedded --version must include the package version"
    );
    if env!("REPOBOX_GIT_SHA").is_empty() {
        assert_eq!(value["data"].get("git_sha"), None);
    } else {
        let git_sha = env!("REPOBOX_GIT_SHA");
        assert_eq!(value["data"]["git_sha"], git_sha);
        assert!(
            git_sha.len() == 12
                && git_sha
                    .chars()
                    .all(|character| character.is_ascii_hexdigit()),
            "embedded git sha must be the 12-char HEAD hex, not a dirty suffix: {git_sha:?}"
        );
        assert!(
            env!("REPOBOX_VERSION").contains(git_sha),
            "embedded --version must include the compile-time git sha"
        );
        assert!(
            !env!("REPOBOX_VERSION").contains("-dirty"),
            "embedded --version must not advertise a dirty suffix"
        );
    }
}

#[test]
fn plain_version_embeds_package_version_and_compile_time_git_sha() {
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(env!("REPOBOX_VERSION")),
        "plain --version stdout {stdout:?} must match the compile-time embed"
    );
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "plain --version stdout {stdout:?} must include the package version"
    );
    assert!(
        !stdout.contains("-dirty"),
        "plain --version stdout {stdout:?} must not advertise a dirty suffix"
    );
    if !env!("REPOBOX_GIT_SHA").is_empty() {
        let git_sha = env!("REPOBOX_GIT_SHA");
        assert!(
            git_sha.len() == 12
                && git_sha
                    .chars()
                    .all(|character| character.is_ascii_hexdigit()),
            "embedded git sha must be the 12-char HEAD hex, not a dirty suffix: {git_sha:?}"
        );
        assert!(
            stdout.contains(git_sha),
            "plain --version stdout {stdout:?} must include the compile-time git sha"
        );
    }
}

#[test]
fn compose_lifecycle_commands_use_the_transformed_project() {
    let repository = fake_repository();
    let git_status = std::process::Command::new("git")
        .args(["-c", "init.defaultBranch=main", "init"])
        .current_dir(repository.path())
        .status()
        .unwrap();
    assert!(git_status.success());
    isolated_command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();
    let argv_log = repository.path().join("docker-argv.log");
    fs::write(&argv_log, "").unwrap();

    isolated_command(repository.path())
        .env("REPOBOX_TEST_REQUIRED_INTERPOLATION", "1")
        .args(["stop", "--json", "--no-input"])
        .assert()
        .success();
    isolated_command(repository.path())
        .env("REPOBOX_TEST_REQUIRED_INTERPOLATION", "1")
        .args(["status", "--json", "--no-input"])
        .assert()
        .success();
    isolated_command(repository.path())
        .env("REPOBOX_TEST_REQUIRED_INTERPOLATION", "1")
        .args(["service", "restart", "app", "--yes", "--json", "--no-input"])
        .assert()
        .success();
    isolated_command(repository.path())
        .env("REPOBOX_TEST_REQUIRED_INTERPOLATION", "1")
        .args(["logs", "--json", "--no-input"])
        .assert()
        .success();

    let invocations = fs::read_to_string(argv_log).unwrap();
    let lifecycle = invocations
        .lines()
        .filter(|line| {
            line.split_whitespace()
                .any(|arg| matches!(arg, "stop" | "ps" | "restart" | "logs"))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        lifecycle.len(),
        4,
        "unexpected Docker calls:\n{invocations}"
    );
    for invocation in lifecycle {
        assert!(
            invocation.contains(" -f - "),
            "lifecycle call did not use stdin: {invocation}"
        );
        assert!(
            !invocation.contains("compose.yaml"),
            "lifecycle call named a source file: {invocation}"
        );
    }
}

#[test]
fn service_token_secret_is_not_an_argv_flag() {
    Command::cargo_bin("repobox")
        .unwrap()
        .args(["auth", "login", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("browser"))
        .stdout(predicate::str::contains("--no-browser"))
        .stdout(predicate::str::contains("PLANETSCALE_SERVICE_TOKEN=secret"))
        .stdout(predicate::str::contains("--token ").not());
}

#[test]
fn human_browser_login_rejects_a_non_tty_before_network_access() {
    Command::cargo_bin("repobox")
        .unwrap()
        .args(["auth", "login", "--no-browser"])
        .assert()
        .code(4)
        .stderr(predicate::str::contains("interactive_shell_required"))
        .stderr(predicate::str::contains("--json --no-input"));
}

#[test]
fn usage_errors_are_structured_when_json_is_requested() {
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .args(["--json", "definitely-not-a-command"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let value: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(value["error"]["kind"], "usage");
    assert_eq!(value["error"]["code"], "cli_usage_error");
}

fn workspace_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/neura-workspace")
}

fn stack_up_error(repository: &Path, mode: &str, binding: &str) -> (i32, serde_json::Value) {
    let output = isolated_command(repository)
        .args(["stack", "up", mode, binding, "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    (
        output.status.code().expect("process exited normally"),
        serde_json::from_slice(&output.stderr).unwrap(),
    )
}

fn assert_stack_error(
    status: i32,
    envelope: &serde_json::Value,
    expected_status: i32,
    code: repobox_core::stack_errors::StackErrorCode,
) {
    assert_eq!(status, expected_status);
    assert_eq!(envelope["schema_version"], 1);
    assert_eq!(
        envelope["error"]["kind"],
        serde_json::to_value(code.kind()).unwrap()
    );
    assert_eq!(envelope["error"]["code"], code.code());
    assert_eq!(envelope["error"]["suggestion"], code.suggestion());
}

/// The names the certified `scripts/modal_neura_start.sh` needs that no
/// secret store owns; the launcher generates or derives every one of them.
const SUPERVISOR_CONTROL_NAMES: [&str; 5] = [
    "MINIO_ROOT_PASSWORD",
    "MINIO_ROOT_USER",
    "NEURA_MODAL_DB",
    "NEURA_SANDBOX_DATA_MODE",
    "NEURA_SANDBOX_STACK",
];

/// The exact environment a `--local postgres` hosted launch must inject when
/// the Infisical bundle carries `NPM_TOKEN` and `WORKOS_API_KEY`.
const EXPECTED_SANDBOX_ENV_NAMES: [&str; 7] = [
    "MINIO_ROOT_PASSWORD",
    "MINIO_ROOT_USER",
    "NPM_TOKEN",
    "NEURA_MODAL_DB",
    "NEURA_SANDBOX_DATA_MODE",
    "NEURA_SANDBOX_STACK",
    "WORKOS_API_KEY",
];

const FAKE_SIDECAR_PRELUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
verb = sys.argv[1]
request = json.load(sys.stdin)
secret_file = os.environ.get("REPOBOX_MODAL_SECRET_FILE")
secret_names = []
secret_mode = None
if secret_file:
    secret_mode = os.stat(secret_file).st_mode & 0o777
    with open(secret_file, encoding="utf-8") as handle:
        payload = json.load(handle)
    if isinstance(payload, dict):
        secret_names = sorted(payload)
    os.unlink(secret_file)
entry = {"verb": verb, **request, "secret_names": secret_names, "secret_mode": secret_mode}
log = Path(__file__).with_suffix(".log")
log.write_text((log.read_text() if log.exists() else "") + json.dumps(entry) + "\n")
"#;

fn fake_modal_sidecar(repository: &Path) -> PathBuf {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("modal-sidecar");
    fs::write(
        &path,
        format!(
            r#"{FAKE_SIDECAR_PRELUDE}
if verb == "reserve":
    print(json.dumps({{"ok": True, "verb": "reserve", "launch_id": request.get("launch_id"), "sandbox_name": request.get("sandbox_name")}}))
elif verb == "create":
    print(json.dumps({{"ok": True, "verb": "create", "sandbox_id": "sb-stub", "sandbox_name": request.get("sandbox_name"), "cache_hit": False, "db_mode": request.get("db_mode") or "postgres", "stack": request.get("stack") or "full", "tunnels": {{"8080": "https://gateway.example.modal.host?drop=1", "9000": "https://minio.example.modal.host?drop=2"}}}}))
elif verb == "exec":
    argv = request.get("argv")
    assert isinstance(argv, list) and all(isinstance(item, str) for item in argv), argv
    print(json.dumps({{"ok": True, "verb": "exec", "event": "line", "stream": "stdout", "line": "argc=%d argv0=%s" % (len(argv), argv[0])}}))
    print(json.dumps({{"ok": True, "verb": "exec", "event": "result", "sandbox_id": request.get("sandbox_id"), "argv_head": argv[0], "workdir": request.get("workdir"), "returncode": int(os.environ.get("REPOBOX_FAKE_EXEC_RETURNCODE") or 0)}}))
elif verb == "terminate":
    print(json.dumps({{"ok": True, "verb": "terminate", "sandbox_id": request.get("sandbox_id")}}))
else:
    print(json.dumps({{"ok": False, "error": "unsupported verb"}}))
    sys.exit(1)
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn fake_modal_sidecar_create_fails(repository: &Path) -> PathBuf {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("modal-sidecar-create-fails");
    fs::write(
        &path,
        format!(
            r#"{FAKE_SIDECAR_PRELUDE}
if verb == "reserve":
    print(json.dumps({{"ok": True, "verb": "reserve", "launch_id": request.get("launch_id"), "sandbox_name": request.get("sandbox_name")}}))
elif verb == "create":
    print(json.dumps({{"ok": False, "error": "create failed after Modal may have started"}}))
    sys.exit(1)
elif verb == "terminate":
    print(json.dumps({{"ok": True, "verb": "terminate", "sandbox_id": None}}))
else:
    print(json.dumps({{"ok": False, "error": "unsupported verb"}}))
    sys.exit(1)
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A sidecar whose `create` blows up before emitting any JSON, writing a
/// traceback that names a secret to stderr. Models a real Modal failure.
fn fake_modal_sidecar_create_crashes(repository: &Path) -> PathBuf {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("modal-sidecar-create-crashes");
    fs::write(
        &path,
        format!(
            r#"{FAKE_SIDECAR_PRELUDE}
if verb == "create":
    print("Traceback (most recent call last):", file=sys.stderr)
    print("modal.exception.RemoteError: image build failed at layer 7", file=sys.stderr)
    print("  secrets={{'GITHUB_TOKEN': 'ghp-supersecret-canary'}}", file=sys.stderr)
    print(json.dumps({{"ok": False, "error": "create failed: modal.exception.RemoteError: image build failed at layer 7; token as-createcanaryvalue rejected; db postgresql://u:p4sscanary@x/y"}}))
    sys.exit(1)
print(json.dumps({{"ok": True, "verb": verb, "sandbox_id": request.get("sandbox_id"), "sandbox_name": request.get("sandbox_name")}}))
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A sidecar that never returns for `create` or `terminate`.
fn fake_modal_sidecar_hangs(repository: &Path) -> PathBuf {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("modal-sidecar-hangs");
    fs::write(
        &path,
        format!(
            r#"{FAKE_SIDECAR_PRELUDE}
if verb == "reserve":
    print(json.dumps({{"ok": True, "verb": "reserve", "launch_id": request.get("launch_id"), "sandbox_name": request.get("sandbox_name")}}))
else:
    time.sleep(600)
"#
        )
        .replace("import json, os, sys", "import json, os, sys, time"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A sidecar that hangs *and* leaves a grandchild running, the production shape
/// (`uv run … python …` puts the Modal client one level below the direct child).
fn fake_modal_sidecar_hangs_with_a_grandchild(repository: &Path, pidfile: &Path) -> PathBuf {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("modal-sidecar-grandchild");
    let pidfile = pidfile.display();
    fs::write(
        &path,
        format!(
            r#"{FAKE_SIDECAR_PRELUDE}
if verb == "reserve":
    print(json.dumps({{"ok": True, "verb": "reserve", "launch_id": request.get("launch_id"), "sandbox_name": request.get("sandbox_name")}}))
else:
    child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(600)"])
    Path("{pidfile}").write_text(str(child.pid))
    time.sleep(600)
"#
        )
        .replace("import json, os, sys", "import json, os, subprocess, sys, time"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// `kill -0`: portable liveness check without adding a dependency to the tests.
fn process_is_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// A sidecar whose terminate failure quotes a token, an env pair, and a
/// database URL in its **structured** `error` field — the path that reaches the
/// `hosted_sandbox_unreaped` event, where stderr filtering never runs.
fn fake_modal_sidecar_terminate_fails_with_secrets(repository: &Path) -> PathBuf {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("modal-sidecar-terminate-leaks");
    fs::write(
        &path,
        format!(
            r#"{FAKE_SIDECAR_PRELUDE}
if verb == "terminate":
    print(json.dumps({{"ok": False, "error": "terminate failed: AuthError: token as-terminatecanary rejected; MODAL_TOKEN_SECRET=as-envpaircanary invalid; db postgresql://u:p4sscanary@x/y"}}))
    sys.exit(1)
print(json.dumps({{"ok": True, "verb": verb, "sandbox_id": "sb-stub", "sandbox_name": request.get("sandbox_name"), "cache_hit": False, "db_mode": request.get("db_mode") or "postgres", "stack": request.get("stack") or "full", "tunnels": {{"8080": "https://gateway.example.modal.host", "9000": "https://minio.example.modal.host"}}}}))
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A sidecar that refuses to terminate: `stack down` cannot prove sandbox death.
fn fake_modal_sidecar_terminate_fails(repository: &Path) -> PathBuf {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("modal-sidecar-terminate-fails");
    fs::write(
        &path,
        format!(
            r#"{FAKE_SIDECAR_PRELUDE}
if verb == "terminate":
    print(json.dumps({{"ok": False, "error": "terminate failed: modal token expired"}}))
    sys.exit(1)
print(json.dumps({{"ok": True, "verb": verb, "sandbox_id": "sb-stub", "sandbox_name": request.get("sandbox_name"), "cache_hit": False, "db_mode": request.get("db_mode") or "postgres", "stack": request.get("stack") or "full", "tunnels": {{"8080": "https://gateway.example.modal.host", "9000": "https://minio.example.modal.host"}}}}))
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The checkout *locks* only. The removal guard lives beside them as a
/// never-unlinked `<lock>.guard` sibling, and counting it as a held lock would
/// make every "the lock was released" assertion below silently false.
fn hosted_lock_files(repository: &Path) -> Vec<PathBuf> {
    let locks = isolated_paths(repository).state_dir.join("hosted/locks");
    let Ok(entries) = fs::read_dir(&locks) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            // A lock is the bare checkout digest; its siblings carry an
            // extension (`.guard`, `.staging-<uuid>`) and are not locks.
            path.extension().is_none()
        })
        .collect()
}

fn hosted_down_args(force: bool) -> Vec<&'static str> {
    let mut args = vec![
        "stack",
        "down",
        "--environment",
        "feature/modal",
        "--json",
        "--no-input",
    ];
    if force {
        args.push("--force");
    }
    args
}

fn fake_sidecar_log(sidecar: &Path) -> Vec<serde_json::Value> {
    let log = sidecar.with_extension("log");
    let Ok(contents) = fs::read_to_string(log) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("sidecar log json"))
        .collect()
}

fn plant_local_stack_state(hosted_record: &Path) {
    let state_path = hosted_record
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("hosted record lives under workspace state")
        .join("stack/state.json");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    fs::write(
        &state_path,
        r#"{
  "state_version": 2,
  "invocation_id": "00000000-0000-4000-8000-000000000099",
  "launch_complete": true,
  "status": {
    "workspace": "platform",
    "environment": "feature/modal",
    "bindings": [],
    "isolation": { "namespace": "test", "namespace_env": {} },
    "runtime": null
  },
  "processes": [],
  "runtimes": [],
  "recorded_at_unix_ms": 1
}"#,
    )
    .unwrap();
}

fn plant_hosted_secret_bundle(repository: &Path, bundle: serde_json::Value) -> PathBuf {
    let path = repository.join("hosted-secret-bundle.json");
    fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    path
}

fn isolated_hosted_command(repository: &Path) -> Command {
    let bundle = plant_hosted_secret_bundle(repository, serde_json::json!({}));
    let mut command = isolated_command(repository);
    command.env("REPOBOX_MODAL_SECRET_BUNDLE_FILE", bundle);
    skip_hosted_readiness_gate(&mut command);
    command
}

/// These tests assert the launch's secret, record, and lock behaviour against a
/// fake sidecar whose tunnels point at a host that never answers, so the
/// host-side readiness gate would spend its whole budget on every one of them.
/// The gate itself is covered end to end in `tests/hosted_lifecycle.rs`.
fn skip_hosted_readiness_gate(command: &mut Command) {
    command.env("REPOBOX_HOSTED_SKIP_READY", "1");
}

/// Give the fixture's `frontend` member a checkout that exists.
///
/// The committed manifest is a copy of the real Neura one, so it declares
/// `frontend` at `../neura-frontend` — a *sibling* of the workspace. Copied
/// into a bare tempdir that sibling would be `/tmp/neura-frontend`, a shared
/// path no test may create, so the member is re-pointed inside the tempdir
/// instead. `stack up` refuses a member whose path is not a directory
/// (`workspace_member_missing`), and these tests are about other things.
///
/// The `..` shape itself is covered by `tests/workspace_member_paths.rs`.
fn with_local_frontend_member(manifest: &str, directory: &Path) -> String {
    fs::create_dir_all(directory.join("neura-frontend")).unwrap();
    manifest.replace("path: ../neura-frontend", "path: neura-frontend")
}

fn hosted_workspace() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let manifest = fs::read_to_string(workspace_fixture().join("repobox.workspace.yml")).unwrap();
    fs::write(
        directory.path().join("repobox.workspace.yml"),
        with_local_frontend_member(&manifest, directory.path()),
    )
    .unwrap();
    let scripts = directory.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::write(scripts.join("modal_neura_start.sh"), "#!/bin/bash\n").unwrap();
    directory
}

/// No `--detach`: under `--hosted modal` it is a no-op (the sandbox is
/// detached by construction) and must never read as a readiness opt-out.
/// The canonical spelling. `--hosted modal` is the deprecated alias and has
/// its own test, so these eleven launch-behaviour tests are not also silently
/// pinning the alias's deprecation diagnostic.
fn hosted_modal_up_args() -> [&'static str; 11] {
    [
        "stack",
        "up",
        "--runtime",
        "modal",
        "--local",
        "postgres",
        "--environment",
        "feature/modal",
        "--yes",
        "--json",
        "--no-input",
    ]
}

fn hosted_record_files(repository: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let workspaces = isolated_paths(repository).state_dir.join("workspaces");
    let Ok(entries) = fs::read_dir(&workspaces) else {
        return found;
    };
    for workspace in entries.flatten() {
        let Ok(environments) = fs::read_dir(workspace.path()) else {
            continue;
        };
        for environment in environments.flatten() {
            let directory = environment.path().join("hosted/modal");
            let Ok(records) = fs::read_dir(directory) else {
                continue;
            };
            for record in records.flatten() {
                if record.path().extension().and_then(|ext| ext.to_str()) == Some("json") {
                    found.push(record.path());
                }
            }
        }
    }
    found
}

fn event_names(events: &[serde_json::Value]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| event["event"].as_str())
        .collect()
}

#[test]
fn live_hosted_modal_up_launches_stub_without_compose() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = jsonl_events(&output.stdout);
    let names = event_names(&events);
    assert!(names.contains(&"hosted_runtime"));
    assert!(names.contains(&"hosted_record_written"));
    assert!(names.contains(&"hosted_checkout_lock"));
    assert!(names.contains(&"hosted_secret_plan"));
    assert!(names.contains(&"hosted_image"));
    assert!(names.contains(&"hosted_tunnel"));
    let secret_plan = events
        .iter()
        .find(|event| event["event"] == "hosted_secret_plan")
        .expect("hosted_secret_plan");
    assert_eq!(secret_plan["data"]["count"], 0);
    assert_eq!(
        secret_plan["data"]["allowlisted_names"],
        serde_json::json!([])
    );
    let image = events
        .iter()
        .find(|event| event["event"] == "hosted_image")
        .expect("hosted_image");
    assert_eq!(image["data"]["cache_hit"], false);
    assert_eq!(image["data"]["db_mode"], "postgres");
    assert_eq!(image["data"]["stack"], "full");
    assert!(image["data"].get("layers").is_none());
    let tunnels: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| event["event"] == "hosted_tunnel")
        .collect();
    assert_eq!(tunnels.len(), 2);
    assert_eq!(tunnels[0]["data"]["port"], 8080);
    assert_eq!(tunnels[0]["data"]["role"], "gateway");
    assert_eq!(
        tunnels[0]["data"]["url"],
        "https://gateway.example.modal.host"
    );
    assert_eq!(tunnels[1]["data"]["port"], 9000);
    assert_eq!(tunnels[1]["data"]["role"], "minio_presign");
    assert_eq!(
        tunnels[1]["data"]["url"],
        "https://minio.example.modal.host"
    );
    let serialized_events = serde_json::to_string(&events).unwrap();
    assert!(!serialized_events.contains('?'));
    assert!(!serialized_events.contains("dev_login_url"));
    let records = hosted_record_files(directory.path());
    assert_eq!(records.len(), 1);
    assert_eq!(
        fs::metadata(&records[0]).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(&records[0]).unwrap()).unwrap();
    assert_eq!(record["provider"], "modal");
    assert_eq!(record["sandbox_id"], "sb-stub");
    assert_eq!(
        record["tunnels"],
        serde_json::json!({
            "8080": "https://gateway.example.modal.host",
            "9000": "https://minio.example.modal.host"
        })
    );
    assert!(record.get("xata").is_none());
    assert!(record.get("dev_login_url").is_none());
    let record_text = serde_json::to_string(&record).unwrap();
    assert!(!record_text.contains('?'));
    assert!(
        !directory
            .path()
            .join(".modal-neura-sandbox.json")
            .exists()
    );
}

#[test]
fn live_hosted_modal_up_fails_when_start_script_is_missing() {
    let directory = tempfile::tempdir().unwrap();
    // Same workspace as `hosted_workspace()` minus the start script — the
    // member checkouts still have to be there, or the launch is refused a step
    // earlier and this test proves nothing about the entrypoint.
    let manifest = fs::read_to_string(workspace_fixture().join("repobox.workspace.yml")).unwrap();
    fs::write(
        directory.path().join("repobox.workspace.yml"),
        with_local_frontend_member(&manifest, directory.path()),
    )
    .unwrap();
    let sidecar = fake_modal_sidecar(directory.path());
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedStartScriptMissing,
    );
    assert!(hosted_record_files(directory.path()).is_empty());
    assert!(
        !directory
            .path()
            .join(".modal-neura-sandbox.json")
            .exists()
    );
}

#[test]
fn live_hosted_modal_up_fails_when_checkout_lock_is_held() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedCheckoutLockHeld,
    );
}

/// ADR 0001 §8: "Release the checkout lock on down or failed create." A create
/// that fails must leave the checkout launchable, never deadlocked behind a lock
/// whose only documented recovery could not clear it.
#[test]
fn live_hosted_modal_releases_lock_when_create_fails() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar_create_fails(directory.path());
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        1,
        repobox_core::stack_errors::StackErrorCode::HostedSidecarFailed,
    );
    assert!(
        hosted_lock_files(directory.path()).is_empty(),
        "a failed create must not strand the checkout lock"
    );
    // The reservation survives on purpose: terminate could not prove the sandbox
    // never existed, and it is the only handle a later reap has.
    assert_eq!(hosted_record_files(directory.path()).len(), 1);
    let retry = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    let retry_envelope: serde_json::Value = serde_json::from_slice(&retry.stderr).unwrap();
    assert_ne!(
        retry_envelope["error"]["code"], "hosted_checkout_lock_held",
        "retry after a failed create must not hit the lock"
    );
}

/// A create that hangs must not block `stack up` forever.
#[test]
fn live_hosted_modal_create_deadline_kills_a_hung_sidecar() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar_hangs(directory.path());
    let started = std::time::Instant::now();
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .env("REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS", "1")
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_mins(1),
        "the deadline must bound a hung bake"
    );
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        1,
        repobox_core::stack_errors::StackErrorCode::HostedSidecarTimeout,
    );
    assert!(
        hosted_lock_files(directory.path()).is_empty(),
        "a timed-out create must not strand the checkout lock"
    );
}

/// Killing only the direct child leaves the Modal client running as a
/// grandchild: it can still finish `Sandbox.create` and bill a sandbox whose id
/// repobox never learned, so `down --force` could only forget it. The timeout
/// must reap the sidecar's whole process group.
#[test]
fn live_hosted_modal_deadline_reaps_the_sidecars_grandchild() {
    let directory = hosted_workspace();
    let pidfile = directory.path().join("grandchild.pid");
    let sidecar = fake_modal_sidecar_hangs_with_a_grandchild(directory.path(), &pidfile);
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .env("REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS", "2")
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        1,
        repobox_core::stack_errors::StackErrorCode::HostedSidecarTimeout,
    );

    let pid = fs::read_to_string(&pidfile).expect("the sidecar must have spawned a grandchild");
    let pid = pid.trim();
    let mut alive = true;
    for _ in 0..50 {
        if !process_is_alive(pid) {
            alive = false;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if alive {
        let _ = std::process::Command::new("kill")
            .args(["-9", pid])
            .status();
    }
    assert!(
        !alive,
        "the timed-out sidecar leaked grandchild pid {pid}: a bake can keep running and bill a sandbox repobox cannot name"
    );
}

/// A real Modal failure must not be reported as "install uv", and its stderr
/// tail must reach the operator without carrying a secret value.
#[test]
fn live_hosted_modal_create_failure_surfaces_redacted_stderr() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar_create_crashes(directory.path());
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        1,
        repobox_core::stack_errors::StackErrorCode::HostedSidecarFailed,
    );
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("image build failed at layer 7"),
        "the real Modal failure must reach the message: {message}"
    );
    assert!(
        message.contains("sidecar stderr (redacted)"),
        "the stderr tail must be surfaced: {message}"
    );
    assert!(
        message.contains("[redacted: line named a secret]"),
        "a stderr line naming a secret must be dropped whole: {message}"
    );
    // The sidecar's structured `error` field is a second, independent path into
    // the envelope: it carries `str(exc)` for any uncaught exception, so it must
    // be masked on the same terms as stderr.
    assert!(
        message.contains("[redacted: token]"),
        "a token-shaped value in the structured error must be masked: {message}"
    );
    assert!(
        message.contains("[redacted: database url]"),
        "a database URL in the structured error must be masked: {message}"
    );
    assert_no_secret_fixtures(
        &output,
        &[
            "ghp-supersecret-canary",
            "GITHUB_TOKEN",
            "as-createcanaryvalue",
            "p4sscanary",
        ],
    );
}

#[test]
fn live_hosted_modal_down_deletes_records() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();
    assert_eq!(hosted_record_files(directory.path()).len(), 1);
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args([
            "stack",
            "down",
            "--environment",
            "feature/modal",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = jsonl_events(&output.stdout);
    let names = event_names(&events);
    assert!(names.contains(&"hosted_record_deleted"));
    assert!(hosted_record_files(directory.path()).is_empty());
    assert!(
        !directory
            .path()
            .join(".modal-neura-sandbox.json")
            .exists()
    );
}

#[test]
fn live_hosted_modal_down_terminates_reservation_without_sandbox_id() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();
    let records = hosted_record_files(directory.path());
    assert_eq!(records.len(), 1);
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&records[0]).unwrap()).unwrap();
    record["sandbox_id"] = serde_json::Value::Null;
    fs::write(&records[0], serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_down_args(false))
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedTerminateUnproven,
    );
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&records[0].display().to_string()),
        "the refusal must name the record path: {message}"
    );
    assert!(
        message.contains("--force"),
        "the refusal must name the exact --force invocation: {message}"
    );
    assert_eq!(hosted_record_files(directory.path()).len(), 1);
    assert_eq!(hosted_lock_files(directory.path()).len(), 1);
    let terminate = fake_sidecar_log(&sidecar)
        .into_iter()
        .find(|entry| entry["verb"] == "terminate")
        .expect("terminate invoked");
    assert!(terminate["sandbox_id"].is_null());
    assert!(
        terminate["sandbox_name"]
            .as_str()
            .unwrap_or_default()
            .starts_with("rbx-")
    );

    // `--force` is the documented escape hatch and must actually clear both.
    let forced = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_down_args(true))
        .output()
        .unwrap();
    assert_eq!(
        forced.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let events = jsonl_events(&forced.stdout);
    assert!(event_names(&events).contains(&"hosted_sandbox_unreaped"));
    assert!(hosted_record_files(directory.path()).is_empty());
    assert!(hosted_lock_files(directory.path()).is_empty());
}

/// A terminate the sidecar cannot complete at all: same refusal, same escape.
#[test]
fn live_hosted_modal_down_force_clears_a_stale_record_and_lock() {
    let directory = hosted_workspace();
    let good = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &good)
        .args(hosted_modal_up_args())
        .assert()
        .success();
    assert_eq!(hosted_record_files(directory.path()).len(), 1);
    assert_eq!(hosted_lock_files(directory.path()).len(), 1);

    let broken = fake_modal_sidecar_terminate_fails(directory.path());
    let refused = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &broken)
        .args(hosted_down_args(false))
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_stack_error(
        refused.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedTerminateUnproven,
    );
    assert_eq!(hosted_record_files(directory.path()).len(), 1);
    assert_eq!(hosted_lock_files(directory.path()).len(), 1);

    let forced = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &broken)
        .args(hosted_down_args(true))
        .output()
        .unwrap();
    assert_eq!(
        forced.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let events = jsonl_events(&forced.stdout);
    let unreaped = events
        .iter()
        .find(|event| event["event"] == "hosted_sandbox_unreaped")
        .expect("hosted_sandbox_unreaped");
    assert_eq!(unreaped["data"]["forced"], true);
    assert_eq!(unreaped["data"]["sandbox_id"], "sb-stub");
    assert!(
        unreaped["data"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("modal token expired")
    );
    assert!(hosted_record_files(directory.path()).is_empty());
    assert!(hosted_lock_files(directory.path()).is_empty());
}

/// The checkout lock is per-worktree; hosted records are per-environment. A
/// `stack down` for a *different* environment must therefore not release it:
/// releasing it would let a second `stack up` from the same checkout take out a
/// second billed sandbox, which ADR 0001:413 forbids ("Two launches from one
/// checkout remain forbidden").
#[test]
fn live_hosted_modal_down_in_another_environment_keeps_the_live_lock() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();
    assert_eq!(hosted_record_files(directory.path()).len(), 1);
    assert_eq!(hosted_lock_files(directory.path()).len(), 1);

    for force in [false, true] {
        let mut args = vec![
            "stack",
            "down",
            "--environment",
            "feature/other",
            "--json",
            "--no-input",
        ];
        if force {
            args.push("--force");
        }
        let foreign = isolated_hosted_command(directory.path())
            .env("REPOBOX_MODAL_SIDECAR", &sidecar)
            .args(&args)
            .output()
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&foreign.stderr).unwrap();
        assert_stack_error(
            foreign.status.code().expect("process exited normally"),
            &envelope,
            3,
            repobox_core::stack_errors::StackErrorCode::StackNotRunning,
        );
        assert!(
            !String::from_utf8_lossy(&foreign.stdout).contains("hosted_checkout_lock"),
            "a foreign-environment down must not report a hosted teardown it did not perform"
        );
        assert_eq!(
            hosted_record_files(directory.path()).len(),
            1,
            "force={force}: the launched environment's record must survive"
        );
        assert_eq!(
            hosted_lock_files(directory.path()).len(),
            1,
            "force={force}: the launched environment's checkout lock must survive"
        );
    }

    // The lock still guards the checkout, so a second launch is still refused —
    // and the refusal names the owning environment and its exact recovery.
    let relaunch = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&relaunch.stderr).unwrap();
    assert_stack_error(
        relaunch.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedCheckoutLockHeld,
    );
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("environment `feature/modal`")
            && message.contains("repobox stack down --environment feature/modal --force"),
        "the refusal must name the owning environment and its recovery: {message}"
    );
    assert_eq!(hosted_record_files(directory.path()).len(), 1);

    // The owning environment can still tear its own launch down.
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_down_args(false))
        .assert()
        .success();
    assert!(hosted_record_files(directory.path()).is_empty());
    assert!(hosted_lock_files(directory.path()).is_empty());
}

/// The sidecar's structured `error` string is provider-controlled text that
/// bypasses the stderr filter entirely: it reaches the refusal envelope and the
/// `hosted_sandbox_unreaped` JSONL event, which `docs/agent-contract.md`
/// promises is secret-redacted.
#[test]
fn live_hosted_modal_unreaped_reason_masks_secret_shaped_values() {
    let directory = hosted_workspace();
    let good = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &good)
        .args(hosted_modal_up_args())
        .assert()
        .success();

    let leaky = fake_modal_sidecar_terminate_fails_with_secrets(directory.path());
    let canaries = ["as-terminatecanary", "as-envpaircanary", "p4sscanary"];

    let refused = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &leaky)
        .args(hosted_down_args(false))
        .output()
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_stack_error(
        refused.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedTerminateUnproven,
    );
    assert_no_secret_fixtures(&refused, &canaries);

    let forced = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &leaky)
        .args(hosted_down_args(true))
        .output()
        .unwrap();
    assert_eq!(
        forced.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let events = jsonl_events(&forced.stdout);
    let unreaped = events
        .iter()
        .find(|event| event["event"] == "hosted_sandbox_unreaped")
        .expect("hosted_sandbox_unreaped");
    let reason = unreaped["data"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("terminate failed: AuthError:"),
        "the diagnostic must survive masking: {reason}"
    );
    assert!(
        reason.contains("[redacted: token]")
            && reason.contains("MODAL_TOKEN_SECRET=[redacted]")
            && reason.contains("[redacted: database url]"),
        "every secret-shaped value must be masked: {reason}"
    );
    assert_no_secret_fixtures(&forced, &canaries);
}

/// A lock with no record — the crash-between-acquire-and-write case the audit
/// reproduced — must be clearable by `stack down` without `--force`.
#[test]
fn live_hosted_modal_down_clears_a_stale_lock_without_a_record() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();
    for record in hosted_record_files(directory.path()) {
        fs::remove_file(record).unwrap();
    }
    assert_eq!(hosted_lock_files(directory.path()).len(), 1);
    // Human mode: the summary line is where an operator reads what happened, and
    // it must not claim a termination that never took place.
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args([
            "stack",
            "down",
            "--environment",
            "feature/modal",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        hosted_lock_files(directory.path()).is_empty(),
        "stack down must release a lock whose record is gone"
    );
    let summary = String::from_utf8_lossy(&output.stdout);
    assert!(
        summary.contains("no launch record remained to terminate"),
        "a stranded-lock teardown must not claim it terminated a sandbox: {summary}"
    );
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();
}

/// With a hosted record present, `stack exec` runs **in the sandbox** and
/// exits with the remote command's own status; `restart` still refuses,
/// because Modal has no in-place restart to implement.
#[test]
fn live_hosted_modal_exec_propagates_the_remote_exit_code_and_restart_fails_closed() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();

    // Exit 7 came back from the *wrong universe* in the audit: the host, with
    // the preprod bundle. It now comes back from the sandbox, and it is still 7.
    let exec = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .env("REPOBOX_FAKE_EXEC_RETURNCODE", "7")
        .args([
            "stack",
            "exec",
            "--environment",
            "feature/modal",
            "--json",
            "--no-input",
            "--",
            "sh",
            "-c",
            "exit 7",
        ])
        .output()
        .unwrap();
    assert_eq!(
        exec.status.code(),
        Some(7),
        "the remote child's exit code is the process exit code; stderr: {}",
        String::from_utf8_lossy(&exec.stderr)
    );
    let stdout = String::from_utf8_lossy(&exec.stdout);
    assert!(
        stdout.contains("\"event\":\"hosted_exec\""),
        "a hosted exec must emit hosted_exec: {stdout}"
    );
    assert!(
        stdout.contains("argc=3"),
        "argv must reach the sidecar as a three-element vector, not a shell string: {stdout}"
    );

    // `--dry-run` previews without contacting the sidecar and mutates nothing.
    let preview = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", "/nonexistent/sidecar-must-not-run")
        .args([
            "stack",
            "exec",
            "--environment",
            "feature/modal",
            "--dry-run",
            "--json",
            "--no-input",
            "--",
            "sh",
            "-c",
            "exit 7",
        ])
        .output()
        .unwrap();
    assert_eq!(
        preview.status.code(),
        Some(0),
        "a hosted exec preview succeeds without running anything; stderr: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let preview_stdout = String::from_utf8_lossy(&preview.stdout);
    assert!(
        preview_stdout.contains("\"executed\":false"),
        "the preview must say it ran nothing: {preview_stdout}"
    );

    let restart = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args([
            "stack",
            "restart",
            "api",
            "--environment",
            "feature/modal",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        restart.stdout.is_empty(),
        "a refused restart must not stream a host plan"
    );
    let envelope: serde_json::Value = serde_json::from_slice(&restart.stderr).unwrap();
    assert_stack_error(
        restart.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedRestartUnsupported,
    );
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no in-place restart"),
        "the refusal must say why, not just that: {envelope}"
    );
}

#[test]
fn live_hosted_modal_down_also_clears_coexisting_local_stack_state() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .assert()
        .success();
    let records = hosted_record_files(directory.path());
    assert_eq!(records.len(), 1);
    let state_path = records[0]
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .unwrap()
        .join("stack/state.json");
    plant_local_stack_state(&records[0]);
    assert!(state_path.exists());
    let output = isolated_hosted_command(directory.path())
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args([
            "stack",
            "down",
            "--environment",
            "feature/modal",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = jsonl_events(&output.stdout);
    let names = event_names(&events);
    assert!(names.contains(&"hosted_record_deleted"));
    assert!(hosted_record_files(directory.path()).is_empty());
    assert!(
        !state_path.exists(),
        "local stack/state.json must be removed on the same stack down"
    );
}

#[test]
fn live_hosted_modal_up_fails_when_uv_is_missing() {
    let directory = hosted_workspace();
    let output = isolated_hosted_command(directory.path())
        .env("PATH", directory.path().join("bin"))
        .env_remove("REPOBOX_MODAL_SIDECAR")
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedSdkUnavailable,
    );
    assert!(
        envelope["error"]["suggestion"]
            .as_str()
            .unwrap_or_default()
            .contains("uv")
    );
    assert!(
        !envelope["error"]["suggestion"]
            .as_str()
            .unwrap_or_default()
            .contains("unimplemented")
    );
}

/// `--hosted modal` still works and still means `--runtime modal`, and says so
/// once per invocation.
///
/// The notice is a diagnostic, so it goes to **stderr** and never into the
/// command's stdout envelope — a deprecation must not change the shape of the
/// plan or the stream an agent is parsing. In JSON mode stderr therefore
/// carries the notice line and then the error envelope, which is why this
/// reads stderr line by line rather than as one document.
#[test]
fn live_hosted_modal_alias_warns_once_and_behaves_as_runtime_modal() {
    let directory = hosted_workspace();
    let alias_argv = [
        "stack",
        "up",
        "--hosted",
        "modal",
        "--hosted",
        "modal",
        "--local",
        "postgres",
        "--share",
        "tailscale",
        "--environment",
        "feature/modal",
        "--yes",
        "--json",
        "--no-input",
    ];
    let output = isolated_hosted_command(directory.path())
        .args(alias_argv)
        .output()
        .unwrap();
    assert!(output.stdout.is_empty(), "a refusal emits no plan");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    let lines = stderr.lines().collect::<Vec<_>>();
    let notices = lines
        .iter()
        .filter(|line| line.contains("hosted_runtime_alias_deprecated"))
        .count();
    assert_eq!(
        notices, 1,
        "the repeatable flag carried the alias twice; the notice fires once: {stderr}"
    );
    let notice: serde_json::Value =
        serde_json::from_str(lines[0]).expect("the notice is a structured line");
    assert_eq!(notice["event"], "hosted_runtime_alias_deprecated");
    assert_eq!(notice["data"]["deprecated"], "--hosted modal");
    assert_eq!(notice["data"]["replacement"], "--runtime modal");

    let envelope: serde_json::Value = serde_json::from_str(lines.last().expect("an envelope"))
        .expect("the error envelope is the last stderr line");
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedShareUnsupported,
    );

    // The canonical spelling is silent, and reaches the identical refusal.
    let canonical = isolated_hosted_command(directory.path())
        .args([
            "stack",
            "up",
            "--runtime",
            "modal",
            "--local",
            "postgres",
            "--share",
            "tailscale",
            "--environment",
            "feature/modal",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    let canonical_stderr = String::from_utf8(canonical.stderr).expect("utf-8 stderr");
    assert!(
        !canonical_stderr.contains("hosted_runtime_alias_deprecated"),
        "the canonical spelling must not warn: {canonical_stderr}"
    );
    let canonical_envelope: serde_json::Value =
        serde_json::from_str(canonical_stderr.trim()).expect("one envelope, no notice");
    assert_eq!(
        canonical_envelope["error"]["code"],
        envelope["error"]["code"]
    );
    assert_eq!(canonical.status.code(), output.status.code());
}

/// Naming two different runtimes in one argv is refused rather than resolved:
/// a silent winner here launches the wrong cloud.
#[test]
fn live_stack_up_refuses_two_named_runtimes() {
    let directory = hosted_workspace();
    let output = isolated_hosted_command(directory.path())
        .args([
            "stack",
            "up",
            "--runtime",
            "daytona",
            "--hosted",
            "modal",
            "--environment",
            "feature/modal",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    let envelope: serde_json::Value =
        serde_json::from_str(stderr.lines().last().expect("an envelope")).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedRuntimeConflict,
    );
}

/// `--runtime daytona` without a credential refuses by name, at parse time,
/// on `--dry-run` as well as on a real launch — rather than previewing a plan
/// it would fail to execute, or answering with an SDK 401 traceback that names
/// no variable and no action.
#[test]
fn live_stack_up_runtime_daytona_without_a_credential_refuses_by_name() {
    let directory = hosted_workspace();
    for extra in [vec![], vec!["--dry-run"]] {
        let mut argv = vec![
            "stack",
            "up",
            "--runtime",
            "daytona",
            "--local",
            "postgres",
            "--environment",
            "feature/modal",
            "--yes",
            "--json",
            "--no-input",
        ];
        argv.extend(extra.iter().copied());
        let output = isolated_hosted_command(directory.path())
            .env_remove("DAYTONA_API_KEY")
            .args(&argv)
            .output()
            .unwrap();
        assert!(output.stdout.is_empty(), "{argv:?} must not emit a plan");
        let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
        let envelope: serde_json::Value =
            serde_json::from_str(stderr.lines().last().expect("an envelope")).unwrap();
        assert_stack_error(
            output.status.code().expect("process exited normally"),
            &envelope,
            2,
            repobox_core::stack_errors::StackErrorCode::DaytonaApiKeyMissing,
        );
        assert!(
            envelope["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("DAYTONA_API_KEY")),
            "the refusal must name the variable to export: {envelope}"
        );
        assert!(hosted_record_files(directory.path()).is_empty());
    }
}

/// Every Daytona-only flag is refused by name under another runtime, at parse
/// time, rather than parsed and ignored. A `--public` that changed nothing
/// would be read back by whoever passed it as a public sandbox.
#[test]
fn live_stack_up_refuses_daytona_only_flags_under_modal() {
    let directory = hosted_workspace();
    for (flag, value) in [
        ("--harness-root", Some("/tmp/harness")),
        ("--data", Some("seed")),
        ("--scenario", Some("helpdesk-midsize")),
        ("--public", None),
        ("--snapshot", Some("some-snapshot")),
    ] {
        for extra in [vec![], vec!["--dry-run"]] {
            let mut argv = vec!["stack", "up", "--runtime", "modal", flag];
            argv.extend(value);
            argv.extend([
                "--local",
                "postgres",
                "--environment",
                "feature/modal",
                "--yes",
                "--json",
                "--no-input",
            ]);
            argv.extend(extra.iter().copied());
            let output = isolated_hosted_command(directory.path())
                .args(&argv)
                .output()
                .unwrap();
            assert!(output.stdout.is_empty(), "{argv:?} must not emit a plan");
            let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
            let envelope: serde_json::Value =
                serde_json::from_str(stderr.lines().last().expect("an envelope")).unwrap();
            assert_stack_error(
                output.status.code().expect("process exited normally"),
                &envelope,
                2,
                repobox_core::stack_errors::StackErrorCode::HostedOperationUnsupported,
            );
            assert!(
                envelope["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains(flag)),
                "the refusal must name the flag: {envelope}"
            );
        }
    }
}

/// `--scenario` names the pack `--data seed` loads (platform spec 045 item
/// 10). A name the supervisor would refuse is refused before any plan; a good
/// name under `seed` parses.
#[test]
fn live_stack_up_scenario_is_checked_at_parse_time() {
    let directory = hosted_workspace();
    let run = |extra: &[&str]| {
        let mut argv = vec!["stack", "up", "--runtime", "daytona"];
        argv.extend_from_slice(extra);
        argv.extend([
            "--local",
            "postgres",
            "--environment",
            "feature/modal",
            "--dry-run",
            "--yes",
            "--json",
            "--no-input",
        ]);
        isolated_hosted_command(directory.path())
            .env("DAYTONA_API_KEY", "dt-not-used-on-a-dry-run")
            .args(&argv)
            .output()
            .unwrap()
    };
    let output = run(&["--scenario", "Helpdesk_Midsize"]);
    assert!(output.stdout.is_empty(), "a bad pack must not emit a plan");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    let envelope: serde_json::Value =
        serde_json::from_str(stderr.lines().last().expect("an envelope")).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedOperationUnsupported,
    );
    assert!(
        envelope["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not a scenario pack name")),
        "{envelope}"
    );
    let output = run(&["--data", "seed", "--scenario", "helpdesk-midsize"]);
    assert!(
        output.status.success(),
        "a valid pack under seed must parse: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The other half of the matrix: under `--runtime daytona` the same flags
/// parse. Checked on `--dry-run`, which returns before anything is created, so
/// the test proves the grammar without a control plane.
#[test]
fn live_stack_up_accepts_daytona_only_flags_under_daytona() {
    let directory = hosted_workspace();
    let harness = directory.path().join("harness");
    std::fs::create_dir_all(harness.join(".git")).unwrap();
    let output = isolated_hosted_command(directory.path())
        .env("DAYTONA_API_KEY", "dt-not-used-on-a-dry-run")
        .args([
            "stack",
            "up",
            "--runtime",
            "daytona",
            "--harness-root",
            harness.to_str().unwrap(),
            "--data",
            "seed",
            "--scenario",
            "helpdesk-midsize",
            "--public",
            "--snapshot",
            "some-snapshot",
            "--local",
            "postgres",
            "--environment",
            "feature/modal",
            "--dry-run",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daytona must accept its own flags: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(hosted_record_files(directory.path()).is_empty());
}

/// `--data` takes exactly `seed`; an unknown token names the only mode.
#[test]
fn live_stack_up_data_mode_rejects_an_unknown_token() {
    let directory = hosted_workspace();
    let output = isolated_hosted_command(directory.path())
        .args([
            "stack",
            "up",
            "--runtime",
            "daytona",
            "--data",
            "restore",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    assert!(
        stderr.contains("`--data seed --scenario <pack>`"),
        "the usage error must name the only mode: {stderr}"
    );
}

/// The removed modes are refused at parse time, under any runtime, with the
/// replacement named, so an old invocation learns what to run instead of a
/// bare "invalid value". Nothing is planned and no record is written.
#[test]
fn live_stack_up_refuses_the_removed_data_modes_with_the_replacement() {
    let directory = hosted_workspace();
    for runtime in ["daytona", "modal"] {
        for mode in ["clone", "branch"] {
            let output = isolated_hosted_command(directory.path())
                .env("DAYTONA_API_KEY", "dt-not-used-on-a-dry-run")
                .args([
                    "stack",
                    "up",
                    "--runtime",
                    runtime,
                    "--data",
                    mode,
                    "--dry-run",
                    "--json",
                    "--no-input",
                ])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{runtime} --data {mode}");
            assert!(
                output.stdout.is_empty(),
                "--data {mode} must not emit a plan"
            );
            let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
            assert!(
                stderr.contains(&format!("`--data {mode}` was removed"))
                    && stderr.contains("`--data seed --scenario <pack>`"),
                "the refusal must name the mode and its replacement: {stderr}"
            );
            assert!(hosted_record_files(directory.path()).is_empty());
        }
    }
}

/// `--data seed` is the default value, and it is still refused under Modal.
/// The flag is an `Option` precisely so that "asked for the default" and "said
/// nothing" are distinguishable, because only the first is a claim about a
/// runtime that cannot honour it.
#[test]
fn live_stack_up_refuses_even_the_default_data_mode_under_modal() {
    let directory = hosted_workspace();
    let output = isolated_hosted_command(directory.path())
        .args([
            "stack",
            "up",
            "--runtime",
            "modal",
            "--data",
            "seed",
            "--local",
            "postgres",
            "--environment",
            "feature/modal",
            "--dry-run",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    let envelope: serde_json::Value =
        serde_json::from_str(stderr.lines().last().expect("an envelope")).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedOperationUnsupported,
    );
}

/// `--frontend-root` is accepted under Modal — it is the flag spelling of the
/// cascade Modal already applies — but a path that is not a worktree is
/// refused before the plan, naming the flag.
#[test]
fn live_stack_up_refuses_a_frontend_root_that_is_not_a_worktree() {
    let directory = hosted_workspace();
    let absent = directory.path().join("no-such-frontend");
    let output = isolated_hosted_command(directory.path())
        .args([
            "stack",
            "up",
            "--runtime",
            "modal",
            "--frontend-root",
            absent.to_str().unwrap(),
            "--local",
            "postgres",
            "--environment",
            "feature/modal",
            "--dry-run",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty(), "no plan for a missing root");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    let envelope: serde_json::Value =
        serde_json::from_str(stderr.lines().last().expect("an envelope")).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedRootMissing,
    );
    assert!(
        envelope["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("--frontend-root")),
        "the refusal must name the flag: {envelope}"
    );
}

/// A launch that passes no new flag is untouched: the fallback cascade may
/// point at a `neura-frontend` sibling that does not exist on this host,
/// and that has never been this command's refusal to make.
#[test]
fn live_stack_up_does_not_validate_a_root_no_flag_named() {
    let directory = hosted_workspace();
    let output = isolated_hosted_command(directory.path())
        .args([
            "stack",
            "up",
            "--runtime",
            "modal",
            "--local",
            "postgres",
            "--environment",
            "feature/modal",
            "--dry-run",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "a derived root must not refuse: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `--runtime modal --branch postgres` maps to `db_mode=xata`, which bakes an
/// image with no `PostgreSQL` while nothing provisions Xata or injects
/// `DATABASE_URL`. It must be refused at plan time, before any sandbox exists,
/// with and without `--dry-run`.
#[test]
fn live_hosted_modal_branch_postgres_refuses_at_plan_time() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    for extra in [vec![], vec!["--dry-run"]] {
        let mut args = vec![
            "stack",
            "up",
            "--runtime",
            "modal",
            "--branch",
            "postgres",
            "--environment",
            "feature/modal",
            "--yes",
            "--json",
            "--no-input",
        ];
        args.extend(extra.iter().copied());
        let output = without_xata_credentials(directory.path())
            .env(
                "REPOBOX_MODAL_SECRET_BUNDLE_FILE",
                plant_hosted_secret_bundle(directory.path(), serde_json::json!({})),
            )
            .env("REPOBOX_MODAL_SIDECAR", &sidecar)
            .args(&args)
            .output()
            .unwrap();
        assert!(output.stdout.is_empty(), "{args:?} must not emit a plan");
        let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_stack_error(
            output.status.code().expect("process exited normally"),
            &envelope,
            2,
            repobox_core::stack_errors::StackErrorCode::HostedBranchUnsupported,
        );
        assert_ne!(envelope["error"]["code"], "xata_api_key_missing");
        assert!(
            envelope["error"]["suggestion"]
                .as_str()
                .unwrap_or_default()
                .contains("--local postgres")
        );
        assert!(hosted_record_files(directory.path()).is_empty());
        assert!(hosted_lock_files(directory.path()).is_empty());
        assert!(fake_sidecar_log(&sidecar).is_empty(), "no sidecar verb ran");
    }
}

fn assert_no_secret_fixtures(output: &std::process::Output, extra: &[&str]) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for fixture in extra {
        assert!(!stdout.contains(fixture), "stdout leaked a secret fixture");
        assert!(!stderr.contains(fixture), "stderr leaked a secret fixture");
    }
}

#[test]
fn live_hosted_modal_secret_plan_filters_deny_list_and_unlinks_file() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    let bundle = serde_json::json!({
        "WORKOS_API_KEY": "allowlisted-workos-fixture",
        "NPM_TOKEN": "allowlisted-npm-fixture",
        "MODAL_TOKEN_ID": "denied-modal-id-fixture",
        "MODAL_TOKEN_SECRET": "denied-modal-secret-fixture",
        "INFISICAL_TOKEN": "denied-infisical-token-fixture",
        "RAILWAY_TOKEN": "denied-railway-token-fixture",
        "XATA_ORG_API_KEY": "denied-xata-org-fixture",
        "DATABASE_URL": "postgres://denied-bundle.example/db"
    });
    let fixtures = [
        "allowlisted-workos-fixture",
        "allowlisted-npm-fixture",
        "denied-modal-id-fixture",
        "denied-modal-secret-fixture",
        "denied-infisical-token-fixture",
        "denied-railway-token-fixture",
        "denied-xata-org-fixture",
        "postgres://denied-bundle.example/db",
    ];
    let output = isolated_command(directory.path())
        .env(
            "REPOBOX_MODAL_SECRET_BUNDLE_FILE",
            plant_hosted_secret_bundle(directory.path(), bundle),
        )
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .env("REPOBOX_HOSTED_SKIP_READY", "1")
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_secret_fixtures(&output, &fixtures);
    let events = jsonl_events(&output.stdout);
    let secret_plan = events
        .iter()
        .find(|event| event["event"] == "hosted_secret_plan")
        .expect("hosted_secret_plan");
    assert_eq!(
        secret_plan["data"]["allowlisted_names"],
        serde_json::json!(["NPM_TOKEN", "WORKOS_API_KEY"])
    );
    assert_eq!(secret_plan["data"]["count"], 2);
    assert_eq!(
        secret_plan["data"]["injected_names"],
        serde_json::json!(EXPECTED_SANDBOX_ENV_NAMES)
    );
    assert_eq!(
        secret_plan["data"]["injected_count"],
        EXPECTED_SANDBOX_ENV_NAMES.len()
    );
    assert_eq!(
        secret_plan["data"]["control_names"],
        serde_json::json!(SUPERVISOR_CONTROL_NAMES)
    );
    let supervisor = events
        .iter()
        .find(|event| event["event"] == "hosted_supervisor_contract")
        .expect("hosted_supervisor_contract");
    assert_eq!(supervisor["data"]["db_mode"], "postgres");
    assert_eq!(supervisor["data"]["data_mode"], "seed");
    assert_eq!(supervisor["data"]["stack"], "full");
    assert_eq!(supervisor["data"]["seed_role"], "unknown");
    let plan = events
        .iter()
        .find(|event| event["event"] == "plan")
        .expect("plan");
    let assignments = plan["data"]["environment_variables"]
        .as_array()
        .expect("environment_variables");
    let assignment_names: Vec<&str> = assignments
        .iter()
        .filter_map(|row| row["name"].as_str())
        .collect();
    assert_eq!(assignment_names, EXPECTED_SANDBOX_ENV_NAMES);
    for row in assignments {
        let name = row["name"].as_str().expect("assignment name");
        let expected_secret = !matches!(
            name,
            "NEURA_MODAL_DB" | "NEURA_SANDBOX_DATA_MODE" | "NEURA_SANDBOX_STACK"
        );
        assert_eq!(
            row["secret"].as_bool(),
            Some(expected_secret),
            "{name} secrecy"
        );
    }
    assert!(assignments.iter().all(|row| row.get("value").is_none()));
    // This fixture's supervisor script names neither seed-role marker, so the
    // host has no evidence and must not warn. In-sandbox Postgres alone is not
    // evidence: it is every hosted plan the launcher accepts (#261).
    assert!(
        !plan["data"]["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .any(|warning| warning["code"] == "hosted_seed_mode_superuser_role"),
        "an unclassifiable checkout must not be warned about the seed-mode superuser role"
    );
    let create = fake_sidecar_log(&sidecar)
        .into_iter()
        .find(|entry| entry["verb"] == "create")
        .expect("create invoked");
    assert_eq!(
        create["secret_names"],
        serde_json::json!(EXPECTED_SANDBOX_ENV_NAMES),
        "the sandbox receives exactly the composed boot contract"
    );
    assert_eq!(create["db_mode"], "postgres");
    assert_eq!(create["stack"], "full");
    assert_eq!(create["secret_mode"].as_u64(), Some(0o600));
    let serialized = serde_json::to_string(&create).unwrap();
    for fixture in fixtures {
        assert!(!serialized.contains(fixture));
    }
    let cache = isolated_paths(directory.path())
        .cache_dir
        .join("hosted/modal");
    if cache.exists() {
        let leftovers = fs::read_dir(&cache)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("secrets-"))
            .count();
        assert_eq!(leftovers, 0);
    }
}

#[test]
fn live_hosted_modal_refuses_literal_npmrc_credential() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    let frontend = directory.path().join("frontend-checkout");
    fs::create_dir_all(&frontend).unwrap();
    fs::write(
        frontend.join(".npmrc"),
        "//npm.pkg.github.com/:_authToken=literal-fixture-not-a-credential\n",
    )
    .unwrap();
    let output = isolated_hosted_command(directory.path())
        .env("NEURA_MODAL_FRONTEND_ROOT", &frontend)
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &envelope,
        2,
        repobox_core::stack_errors::StackErrorCode::HostedNpmrcLiteralCredential,
    );
    assert_no_secret_fixtures(&output, &["literal-fixture-not-a-credential"]);
    assert!(hosted_record_files(directory.path()).is_empty());
}

#[test]
fn live_hosted_modal_accepts_npmrc_env_ref() {
    let directory = hosted_workspace();
    let sidecar = fake_modal_sidecar(directory.path());
    let frontend = directory.path().join("frontend-checkout");
    fs::create_dir_all(&frontend).unwrap();
    fs::write(
        frontend.join(".npmrc"),
        "//npm.pkg.github.com/:_authToken=${NPM_TOKEN}\n# comment mentions _password=ignored\n",
    )
    .unwrap();
    let output = isolated_command(directory.path())
        .env("NEURA_MODAL_FRONTEND_ROOT", &frontend)
        .env(
            "REPOBOX_MODAL_SECRET_BUNDLE_FILE",
            plant_hosted_secret_bundle(
                directory.path(),
                serde_json::json!({ "NPM_TOKEN": "allowlisted-npm-fixture" }),
            ),
        )
        .env("REPOBOX_MODAL_SIDECAR", &sidecar)
        .env("REPOBOX_HOSTED_SKIP_READY", "1")
        .args(hosted_modal_up_args())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_secret_fixtures(&output, &["allowlisted-npm-fixture"]);
    let events = jsonl_events(&output.stdout);
    let secret_plan = events
        .iter()
        .find(|event| event["event"] == "hosted_secret_plan")
        .expect("hosted_secret_plan");
    assert_eq!(
        secret_plan["data"]["allowlisted_names"],
        serde_json::json!(["NPM_TOKEN"])
    );
}

#[test]
fn stack_requires_workspace_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let output = isolated_command(directory.path())
        .args(["stack", "up", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &error,
        3,
        repobox_core::stack_errors::StackErrorCode::WorkspaceManifestNotFound,
    );
}

#[test]
fn stack_list_requires_workspace_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let output = isolated_command(directory.path())
        .args(["stack", "list", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &error,
        3,
        repobox_core::stack_errors::StackErrorCode::WorkspaceManifestNotFound,
    );
}

#[test]
fn stack_list_reports_a_cold_workspace_as_not_running() {
    let repository = workspace_only_checkout();
    let output = isolated_command(repository.path())
        .env_remove("REPOBOX_ENV")
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .args([
            "stack",
            "list",
            "--environment",
            "sandbox-demo",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["command"], "stack list");
    assert_eq!(
        value["data"],
        serde_json::json!({
            "workspace": "platform",
            "environment": "sandbox-demo",
            "running": false,
            "runtime": null
        })
    );
    assert!(value.get("event").is_none());
}

#[test]
fn stack_list_remote_is_unchanged_without_xata_credentials() {
    let repository = workspace_only_checkout();
    let output = without_xata_credentials(repository.path())
        .args(["stack", "list", "--remote", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "xata_api_key_missing");
    assert_eq!(output.status.code(), Some(4));
}

/// A checkout that carries only `repobox.workspace.yml`, exactly like the repo
/// root the P2-8 nightly reaper runs `stack prune` from.
fn workspace_only_checkout() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    fs::copy(
        workspace_fixture().join("repobox.workspace.yml"),
        directory.path().join("repobox.workspace.yml"),
    )
    .unwrap();
    assert!(
        !directory
            .path()
            .join(repobox_core::config::CONFIG_FILE_NAME)
            .exists()
    );
    directory
}

/// Pin the Xata credential lookup to "absent" without consulting the host
/// keyring, so the boundary a test reaches is the same on every machine.
fn without_xata_credentials(repository: &Path) -> Command {
    let paths = isolated_paths(repository);
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::write(
        paths.credentials_file(),
        r#"{"schema_version":3,"items":{},"removed_items":["provider.xata"]}"#,
    )
    .unwrap();
    let mut command = isolated_command(repository);
    command
        .env_remove("REPOBOX_XATA_API_KEY")
        .env_remove("XATA_API_KEY");
    command
}

#[test]
fn remote_registry_commands_resolve_a_workspace_only_checkout_up_to_the_credential_boundary() {
    let repository = workspace_only_checkout();

    for arguments in [
        vec![
            "stack",
            "prune",
            "--older-than",
            "72h",
            "--yes",
            "--json",
            "--no-input",
            "--dry-run",
        ],
        vec!["stack", "list", "--remote", "--json", "--no-input"],
    ] {
        let output = without_xata_credentials(repository.path())
            .args(&arguments)
            .output()
            .unwrap();
        assert!(output.stdout.is_empty(), "{arguments:?}");
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        // Configuration resolved from the manifest alone; the run stops where
        // the credential is read, not at `.repobox.yml` discovery.
        assert_eq!(
            error["error"]["code"], "xata_api_key_missing",
            "{arguments:?}"
        );
        assert_eq!(output.status.code(), Some(4), "{arguments:?}");
    }
}

#[test]
fn remote_registry_commands_still_report_a_missing_project_config_without_a_manifest() {
    let repository = tempfile::tempdir().unwrap();
    let output = without_xata_credentials(repository.path())
        .args(["stack", "list", "--remote", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "config_not_found");
}

#[test]
fn stack_rejects_unknown_binding() {
    let (status, error) = stack_up_error(&workspace_fixture(), "--local", "missing");
    assert_stack_error(
        status,
        &error,
        3,
        repobox_core::stack_errors::StackErrorCode::UnknownBinding,
    );
}

#[test]
fn stack_rejects_conflicting_mode_flags() {
    let output = isolated_command(&workspace_fixture())
        .args([
            "stack",
            "up",
            "--local",
            "api",
            "--shared",
            "api",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_stack_error(
        output.status.code().expect("process exited normally"),
        &error,
        2,
        repobox_core::stack_errors::StackErrorCode::ConflictingModeFlags,
    );
}

#[test]
fn stack_rejects_illegal_mode_for_kind() {
    let (status, error) = stack_up_error(&workspace_fixture(), "--branch", "api");
    assert_stack_error(
        status,
        &error,
        2,
        repobox_core::stack_errors::StackErrorCode::IllegalModeForKind,
    );
}

#[test]
fn detect_and_init_cover_every_postgres_service() {
    let repository = fake_repository();
    let detected = command(repository.path())
        .args(["config", "detect", "--json"])
        .output()
        .unwrap();
    assert!(detected.status.success());
    let detected: serde_json::Value = serde_json::from_slice(&detected.stdout).unwrap();
    assert_eq!(detected["data"]["driver"], "compose");
    assert_eq!(detected["data"]["services"].as_array().unwrap().len(), 3);

    let initialized = command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let initialized: serde_json::Value = serde_json::from_slice(&initialized.stdout).unwrap();
    assert_eq!(initialized["data"]["services"].as_array().unwrap().len(), 2);
    assert!(initialized["data"]["undo_command"].is_null());
    assert!(initialized["data"]["undo_reason"].is_string());
    assert!(repository.path().join(".repobox.yml").is_file());
    let config = fs::read_to_string(repository.path().join(".repobox.yml")).unwrap();
    assert!(config.contains("DATABASE_URL"));
    assert!(config.contains("DB_DIRECT_DATABASE_URL"));
    assert!(
        fs::read_to_string(repository.path().join("CLAUDE.md"))
            .unwrap()
            .contains("<!-- repobox:start -->")
    );
    assert!(
        fs::read_to_string(repository.path().join("AGENTS.md"))
            .unwrap()
            .contains("repobox agent-context --json")
    );
}

#[test]
fn logs_environment_flag_overrides_repobox_env() {
    let repository = fake_repository();
    isolated_command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();

    isolated_command(repository.path())
        .env("REPOBOX_ENV", "invalid environment")
        .args(["logs", "app", "--json", "--no-input"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("invalid_environment_name"));

    isolated_command(repository.path())
        .env("REPOBOX_ENV", "invalid environment")
        .args([
            "logs",
            "app",
            "--environment",
            "smoke/e2e",
            "--tail",
            "1",
            "--json",
            "--no-input",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"event\":\"log\""));
}

#[test]
fn environment_dry_run_needs_no_provider_credentials() {
    let repository = fake_repository();
    command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();
    let output = command(repository.path())
        .env_remove("PLANETSCALE_SERVICE_TOKEN_ID")
        .env_remove("PLANETSCALE_SERVICE_TOKEN")
        .args([
            "env",
            "create",
            "feature/dry-run",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["operation"], "environment_create");
}

#[test]
fn environment_delete_dry_run_lists_exact_checkpointed_targets() {
    let repository = fake_repository();
    isolated_command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();
    let config = RepoboxConfig::load(&repository.path().join(".repobox.yml")).unwrap();
    let environment = "feature/delete-plan";
    let canonical = provider_branch_name(config.project.id, environment).unwrap();
    let paths = isolated_paths(repository.path());
    let state_store = StateStore::new(paths.state(config.project.id));
    let mut state = ProjectState::new(config.project.id);
    let mut record = EnvironmentRecord::new(environment, &canonical);
    record.status = EnvironmentStatus::Ready;
    record.databases.insert(
        "db".to_owned(),
        DatabaseBinding {
            service: "db".to_owned(),
            provider: "planetscale".to_owned(),
            organization: "checkpointed-org".to_owned(),
            database: "checkpointed-db".to_owned(),
            branch: canonical.clone(),
            role_id: "role-1".to_owned(),
            role_name: "repobox-db".to_owned(),
            ready: true,
            updated_at: Utc::now(),
        },
    );
    state.environments.insert(environment.to_owned(), record);
    state_store.save(&state).unwrap();

    let output = isolated_command(repository.path())
        .args([
            "env",
            "delete",
            environment,
            "--dry-run",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["operation"], "environment_delete");
    assert_eq!(value["data"]["rollback_available"], false);
    assert_eq!(
        value["data"]["provider_calls"],
        serde_json::json!([{
            "provider": "planetscale",
            "action": "delete_branch",
            "resource": format!("checkpointed-org/checkpointed-db/{canonical} (db)"),
        }])
    );
}

#[test]
fn job_resume_requires_structured_confirmation_before_provider_access() {
    let (repository, job, ledger) = repository_with_resumable_job(JobKind::EnvironmentCreate);
    let before = fs::read(&ledger).unwrap();
    let output = isolated_command(repository.path())
        .args(["job", "resume", &job.id.to_string(), "--json", "--no-input"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "usage");
    assert_eq!(error["error"]["code"], "confirmation_required");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&job.id.to_string())
    );
    assert_eq!(fs::read(&ledger).unwrap(), before);
}

#[test]
fn pull_job_resume_requires_confirmation_before_runtime_or_provider_access() {
    let (repository, job, ledger) = repository_with_resumable_job(JobKind::EnvironmentPull);
    let before = fs::read(&ledger).unwrap();
    let output = isolated_command(repository.path())
        .args(["job", "resume", &job.id.to_string(), "--json", "--no-input"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "confirmation_required");
    assert_eq!(fs::read(&ledger).unwrap(), before);
}

#[test]
fn run_blocks_old_deleted_pull_before_provider_or_runtime_mutation() {
    let (error, job_id) = blocked_run_error_for_old_deleted_pull(JobStatus::Degraded);
    assert_eq!(error["error"]["code"], "environment_recovery_required");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&job_id)
    );
    assert!(
        error["error"]["suggestion"]
            .as_str()
            .unwrap()
            .contains(&job_id)
    );
}

#[test]
fn run_requires_delete_after_an_old_deleted_pull_is_canceled() {
    let (error, job_id) = blocked_run_error_for_old_deleted_pull(JobStatus::Canceled);
    assert_eq!(error["error"]["code"], "environment_recovery_required");
    let suggestion = error["error"]["suggestion"].as_str().unwrap();
    assert!(suggestion.contains(&job_id));
    assert!(suggestion.contains("repobox env delete feature/run-guard --yes"));
    assert!(!suggestion.contains("job resume"));
}

#[test]
fn job_resume_yes_satisfies_the_confirmation_gate() {
    let (repository, job, ledger) = repository_with_resumable_job(JobKind::EnvironmentCreate);
    let before = fs::read(&ledger).unwrap();
    let output = isolated_command(repository.path())
        .env("PLANETSCALE_SERVICE_TOKEN_ID", "test-id")
        .args([
            "job",
            "resume",
            &job.id.to_string(),
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(4));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "incomplete_planetscale_environment");
    assert_eq!(fs::read(&ledger).unwrap(), before);
}

#[test]
fn job_resume_dry_run_needs_no_confirmation_or_provider_credentials() {
    let (repository, job, ledger) = repository_with_resumable_job(JobKind::EnvironmentCreate);
    let before = fs::read(&ledger).unwrap();
    let output = isolated_command(repository.path())
        .args([
            "job",
            "resume",
            &job.id.to_string(),
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["command"], "job resume");
    assert_eq!(value["data"]["operation"], "environment_create");
    assert_eq!(value["data"]["environment"], job.environment);
    assert_eq!(fs::read(&ledger).unwrap(), before);
}

#[test]
fn config_update_accepts_piped_json_without_writing_on_dry_run() {
    let repository = fake_repository();
    command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();
    let before = fs::read(repository.path().join(".repobox.yml")).unwrap();
    command(repository.path())
        .args(["config", "update", "--dry-run", "--json", "--no-input"])
        .write_stdin(r#"{"data":{"allow_copy":true}}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""allow_copy": true"#));
    assert_eq!(
        fs::read(repository.path().join(".repobox.yml")).unwrap(),
        before
    );
}

#[test]
fn committed_schema_snapshots_match_the_binary() {
    let repository_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::cargo_bin("repobox")
        .unwrap()
        .current_dir(&repository_root)
        .args(["agent-context", "--schemas", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for (key, file) in [
        ("config", "config-v1.json"),
        ("success", "success-v1.json"),
        ("error", "error-v1.json"),
        ("stream", "stream-v1.json"),
        ("mutation", "mutation-v1.json"),
        ("dry_run", "dry-run-v1.json"),
        ("stack_plan", "stack-plan-v1.json"),
        ("stack_status", "stack-status-v1.json"),
        ("stack_list", "stack-list-v1.json"),
        ("browser_session", "browser-session-v1.json"),
        ("evidence_run", "evidence-run-v1.json"),
        ("workspace_config", "workspace-config-v1.json"),
    ] {
        let expected: serde_json::Value = serde_json::from_slice(
            &fs::read(repository_root.join("docs/schemas").join(file)).unwrap(),
        )
        .unwrap();
        assert_eq!(value["data"]["schemas"][key], expected, "{file} drifted");
    }
}

#[test]
fn init_dry_run_writes_nothing() {
    let repository = fake_repository();
    command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .assert()
        .success();
    assert!(!repository.path().join(".repobox.yml").exists());
    assert!(!repository.path().join("CLAUDE.md").exists());
    assert!(!repository.path().join("AGENTS.md").exists());
}

fn git_init(repository: &Path) {
    assert!(
        std::process::Command::new("git")
            .args(["-c", "init.defaultBranch=main", "init"])
            .current_dir(repository)
            .status()
            .unwrap()
            .success()
    );
}

fn workspace_init_command(repository: &Path) -> Command {
    let mut command = isolated_command(repository);
    command
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE");
    command
}

fn assert_workspace_init_stack_plan(value: &serde_json::Value) {
    assert!(
        value["data"]["stack_plan"].is_object(),
        "workspace init must return one stack-up dry-run plan: {value}"
    );
    assert_eq!(value["data"]["stack_plan"]["operation"], "up");
}

#[test]
fn init_workspace_json_no_input_writes_a_loadable_manifest() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    let output = workspace_init_command(repository.path())
        .args(["init", "--workspace", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let manifest = repository.path().join("repobox.workspace.yml");
    assert!(manifest.is_file());
    let loaded = repobox_core::workspace::WorkspaceConfig::load(&manifest)
        .expect("init --workspace must write a loadable manifest");
    loaded.validate().expect("written skeleton must validate");
    assert_eq!(
        loaded.workspace.id.to_string(),
        value["data"]["workspace_id"].as_str().unwrap()
    );
    assert_eq!(loaded.data.base_environment, "preprod");
    assert_eq!(loaded.members.len(), 1);
    assert_eq!(loaded.members[0].path, PathBuf::from("."));
    assert_eq!(loaded.members[0].git.base_branch, "main");
    assert!(loaded.bindings.is_empty());
    assert!(loaded.state.is_empty());
    assert_workspace_init_stack_plan(&value);
}

#[test]
fn init_workspace_without_force_conflicts_on_a_second_run() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    workspace_init_command(repository.path())
        .args(["init", "--workspace", "--json", "--no-input"])
        .assert()
        .success();
    let before = fs::read(repository.path().join("repobox.workspace.yml")).unwrap();
    let output = workspace_init_command(repository.path())
        .args(["init", "--workspace", "--json", "--no-input"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "conflict");
    assert_eq!(error["error"]["code"], "config_already_exists");
    let suggestion = error["error"]["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("config validate") && suggestion.contains("init --workspace --force"),
        "{suggestion}"
    );
    assert_eq!(
        fs::read(repository.path().join("repobox.workspace.yml")).unwrap(),
        before
    );
}

#[test]
fn init_workspace_force_overwrites_an_existing_manifest() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    let manifest = repository.path().join("repobox.workspace.yml");
    workspace_init_command(repository.path())
        .args(["init", "--workspace", "--json", "--no-input"])
        .assert()
        .success();
    let first = repobox_core::workspace::WorkspaceConfig::load(&manifest).unwrap();
    let output = workspace_init_command(repository.path())
        .args(["init", "--workspace", "--force", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let loaded = repobox_core::workspace::WorkspaceConfig::load(&manifest)
        .expect("init --workspace --force must write a loadable manifest");
    loaded
        .validate()
        .expect("overwritten skeleton must validate");
    assert_ne!(loaded.workspace.id, first.workspace.id);
    assert_eq!(
        loaded.workspace.id.to_string(),
        value["data"]["workspace_id"].as_str().unwrap()
    );
    assert_workspace_init_stack_plan(&value);
}

#[test]
fn init_workspace_dry_run_writes_nothing() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    let output = workspace_init_command(repository.path())
        .args(["init", "--workspace", "--dry-run", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["dry_run"], true);
    assert_workspace_init_stack_plan(&value);
    assert!(!repository.path().join("repobox.workspace.yml").exists());
    assert!(!repository.path().join(".repobox.yml").exists());
}

#[test]
fn init_help_contains_examples_including_workspace() {
    Command::cargo_bin("repobox")
        .unwrap()
        .args(["init", "--help"])
        .assert()
        .success()
        .stdout(predicate::function(|stdout: &str| {
            stdout.lines().any(|line| line == "EXAMPLES:")
        }))
        .stdout(predicate::str::contains("repobox init --workspace"));
}

#[test]
fn init_workspace_returns_up_plan_with_leftover_repobox_local() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    let output = isolated_command(repository.path())
        .env("REPOBOX_LOCAL", "web")
        .args(["init", "--workspace", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_workspace_init_stack_plan(&value);
}

#[test]
fn init_workspace_without_git_does_not_report_success() {
    let repository = tempfile::tempdir().unwrap();
    for extra in [Vec::<&str>::new(), vec!["--dry-run"]] {
        let output = workspace_init_command(repository.path())
            .args(["init", "--workspace", "--json", "--no-input"])
            .args(&extra)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "extra={extra:?} stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "usage");
        assert_eq!(error["error"]["code"], "git_metadata_unavailable");
        assert!(!repository.path().join("repobox.workspace.yml").exists());
        assert!(!error["data"]["stack_plan"].is_object());
    }
}

#[test]
fn config_validate_discovers_and_accepts_a_workspace_manifest() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    workspace_init_command(repository.path())
        .args(["init", "--workspace", "--json", "--no-input"])
        .assert()
        .success();

    for arguments in [
        vec!["config", "validate", "--json", "--no-input"],
        vec![
            "config",
            "validate",
            "repobox.workspace.yml",
            "--json",
            "--no-input",
        ],
    ] {
        let output = isolated_command(repository.path())
            .args(&arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["data"]["valid"], true, "{arguments:?}");
        assert_eq!(value["data"]["version"], 1, "{arguments:?}");
        let path = value["data"]["path"].as_str().unwrap();
        assert!(
            path.ends_with("repobox.workspace.yml"),
            "{arguments:?}: {path}"
        );
    }
}

#[test]
fn config_validate_still_discovers_a_project_config() {
    let repository = fake_repository();
    isolated_command(repository.path())
        .args([
            "init",
            "--organization",
            "acme",
            "--yes",
            "--no-input",
            "--json",
        ])
        .assert()
        .success();
    let output = isolated_command(repository.path())
        .args(["config", "validate", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["valid"], true);
    let path = value["data"]["path"].as_str().unwrap();
    assert!(path.ends_with(".repobox.yml"), "{path}");
}

#[test]
fn config_not_found_with_a_workspace_does_not_suggest_bare_init() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    workspace_init_command(repository.path())
        .args(["init", "--workspace", "--json", "--no-input"])
        .assert()
        .success();
    let output = isolated_command(repository.path())
        .args(["config", "view", "--json", "--no-input"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "config_not_found");
    let suggestion = error["error"]["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("config validate") || suggestion.contains("init --workspace --force"),
        "{suggestion}"
    );
    assert!(!suggestion.contains("then `repobox init`"), "{suggestion}");
}

#[test]
fn init_without_workspace_does_not_loop_when_a_workspace_exists() {
    let repository = tempfile::tempdir().unwrap();
    git_init(repository.path());
    workspace_init_command(repository.path())
        .args(["init", "--workspace", "--json", "--no-input"])
        .assert()
        .success();
    let output = isolated_command(repository.path())
        .args(["init", "--organization", "acme", "--json", "--no-input"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "wrong_config_surface");
    let suggestion = error["error"]["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("init --workspace --force"),
        "{suggestion}"
    );
    assert!(!suggestion.contains("`repobox init`"), "{suggestion}");
}

const STACK_TEST_WORKSPACE_ID: &str = "8d7ae74e-346e-4e25-842d-8ac16e724abb";
const STACK_TEST_ENVIRONMENT: &str = "feature/lifecycle-test";

fn lifecycle_workspace() -> tempfile::TempDir {
    let repository = tempfile::tempdir().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["-c", "init.defaultBranch=main", "init"])
            .current_dir(repository.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args(["checkout", "-b", STACK_TEST_ENVIRONMENT])
            .current_dir(repository.path())
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(repository.path().join("bin")).unwrap();
    let infisical = repository.path().join("bin/infisical");
    fs::write(
        &infisical,
        "#!/bin/sh\nprintf 'BUNDLE_VALUE=bundle-secret\\0'\n",
    )
    .unwrap();
    fs::set_permissions(&infisical, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        repository.path().join("repobox.workspace.yml"),
        format!(
            r#"version: 1
workspace:
  id: {STACK_TEST_WORKSPACE_ID}
  name: lifecycle-test
members:
  - name: app
    repo: abhirupghosh/lifecycle-test
    path: .
    git: {{ base_branch: main }}
data:
  base_environment: preprod
bindings:
  api:
    member: app
    role: http
    local:
      exec: [sh, -c, "trap 'exit 0' TERM INT; while :; do sleep 1; done"]
      url: "http://url-user:url-password@127.0.0.1:18080/?token=query-secret#fragment-secret"
      health: /health
    publishes:
      API_URL: "{{url}}"
state: {{}}
secrets:
  source: infisical
  paths: {{ backend: /api, frontend: /frontend, tooling: /repobox }}
  generated_stable: []
  overrides: {{}}
"#
        ),
    )
    .unwrap();
    repository
}

fn lifecycle_state_path(repository: &Path) -> PathBuf {
    let workspace_id = uuid::Uuid::parse_str(STACK_TEST_WORKSPACE_ID).unwrap();
    isolated_paths(repository)
        .workspace_state(workspace_id, STACK_TEST_ENVIRONMENT)
        .join("stack/state.json")
}

fn lifecycle_command(repository: &Path) -> Command {
    let mut command = isolated_command(repository);
    command.env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT);
    command
}

fn start_lifecycle_stack(repository: &Path) -> serde_json::Value {
    let output = lifecycle_command(repository)
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--local",
            "api",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&fs::read(lifecycle_state_path(repository)).unwrap()).unwrap()
}

fn crash_lifecycle_stack(repository: &Path, stage: &str) -> std::process::Output {
    lifecycle_command(repository)
        .env("REPOBOX_TEST_STACK_CRASH_STAGE", stage)
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--local",
            "api",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap()
}

fn persisted_pid(state: &serde_json::Value) -> u32 {
    u32::try_from(state["processes"][0]["supervisor_pid"].as_u64().unwrap()).unwrap()
}

fn process_exists(pid: u32) -> bool {
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap()),
        None,
    )
    .is_ok()
}

fn wait_for_process_exit(pid: u32) {
    for _ in 0..100 {
        if !process_exists(pid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("process {pid} remained alive");
}

fn wait_for_path(path: &Path) {
    for _ in 0..100 {
        if path.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timed out waiting for {}", path.display());
}

fn force_stop_process(state: &serde_json::Value) {
    let process_group =
        i32::try_from(state["processes"][0]["process_group_id"].as_i64().unwrap()).unwrap();
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(process_group),
        nix::sys::signal::Signal::SIGKILL,
    );
}

#[test]
fn stack_down_stops_children() {
    let repository = lifecycle_workspace();
    let state = start_lifecycle_stack(repository.path());
    let pid = persisted_pid(&state);
    assert!(process_exists(pid));

    lifecycle_command(repository.path())
        .args([
            "stack",
            "down",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--dry-run",
            "--yes",
            "--json",
            "--no-input",
        ])
        .assert()
        .success();
    assert!(process_exists(pid), "dry-run signalled the stack child");
    assert!(
        lifecycle_state_path(repository.path()).exists(),
        "dry-run removed durable state"
    );

    let output = lifecycle_command(repository.path())
        .args([
            "stack",
            "down",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!lifecycle_state_path(repository.path()).exists());
    for _ in 0..100 {
        if !process_exists(pid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("stack child {pid} remained alive after down");
}

#[test]
fn stack_status_shape() {
    let repository = lifecycle_workspace();
    let state = start_lifecycle_stack(repository.path());
    let output = lifecycle_command(repository.path())
        .args([
            "stack",
            "status",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    force_stop_process(&state);
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["command"], "stack status");
    let binding = &value["data"]["bindings"][0];
    for key in ["name", "mode", "mode_source", "url", "health_state"] {
        assert!(binding.get(key).is_some(), "missing status field {key}");
    }
    assert_eq!(binding["mode"], "local");
    assert_eq!(binding["mode_source"], "flag");
}

#[test]
fn stack_status_stale_pid() {
    let repository = lifecycle_workspace();
    let state = start_lifecycle_stack(repository.path());
    force_stop_process(&state);
    std::thread::sleep(std::time::Duration::from_millis(100));
    let output = lifecycle_command(repository.path())
        .args([
            "stack",
            "status",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["bindings"][0]["health_state"], "unhealthy");
    assert!(
        value["data"]["bindings"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("no longer running")
    );
}

#[test]
fn stack_down_refuses_reused_pid() {
    let repository = lifecycle_workspace();
    let mut state = start_lifecycle_stack(repository.path());
    let pid = persisted_pid(&state);
    state["processes"][0]["supervisor_start_identity"] = serde_json::json!("forged-start-identity");
    fs::write(
        lifecycle_state_path(repository.path()),
        serde_json::to_vec(&state).unwrap(),
    )
    .unwrap();
    let output = lifecycle_command(repository.path())
        .args([
            "stack",
            "down",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5));
    assert!(
        process_exists(pid),
        "identity mismatch signalled the process"
    );
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "stack_state_invalid");
    force_stop_process(&state);
}

#[test]
fn stack_state_invalid_is_non_mutating_conflict() {
    let repository = lifecycle_workspace();
    let path = lifecycle_state_path(repository.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for invalid in [
        b"not-json".to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "state_version": 99,
            "status": {
                "workspace": "test",
                "environment": STACK_TEST_ENVIRONMENT,
                "bindings": [],
                "isolation": {"namespace": "rbx-test", "namespace_env": {}}
            },
            "processes": [],
            "recorded_at_unix_ms": 1
        }))
        .unwrap(),
    ] {
        fs::write(&path, &invalid).unwrap();
        let output = lifecycle_command(repository.path())
            .args([
                "stack",
                "down",
                "--environment",
                STACK_TEST_ENVIRONMENT,
                "--yes",
                "--json",
                "--no-input",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(5));
        assert_eq!(fs::read(&path).unwrap(), invalid);
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "stack_state_invalid");
    }
}

#[test]
fn stack_state_is_atomic_private_and_secret_free() {
    let repository = lifecycle_workspace();
    let state = start_lifecycle_stack(repository.path());
    let path = lifecycle_state_path(repository.path());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    for lock in ["state.lock", "state.launch.lock"] {
        assert_eq!(
            fs::metadata(path.parent().unwrap().join(lock))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "{lock} was not private"
        );
    }
    let artifacts = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<std::collections::BTreeSet<_>>();
    let endpoint_name = state["processes"][0]["native_control"]["endpoint_name"]
        .as_str()
        .unwrap();
    assert_eq!(endpoint_name, "native-api.sock");
    let endpoint = path.parent().unwrap().join(endpoint_name);
    let endpoint_metadata = fs::symlink_metadata(&endpoint).unwrap();
    assert!(endpoint_metadata.file_type().is_socket());
    assert_eq!(endpoint_metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        artifacts,
        std::collections::BTreeSet::from([
            endpoint_name.into(),
            "state.json".into(),
            "state.launch.lock".into(),
            "state.lock".into(),
        ]),
        "atomic write left an unexpected state artifact"
    );
    let contents = fs::read_to_string(&path).unwrap();
    for sentinel in [
        "bundle-secret",
        "url-user",
        "url-password",
        "query-secret",
        "fragment-secret",
        "environment_variables",
        "attachment_env",
        "argv",
        "raw-launch-token-sentinel",
    ] {
        assert!(
            !contents.contains(sentinel),
            "persisted sentinel {sentinel}"
        );
    }
    assert!(state["status"]["bindings"][0]["url"].is_null());
    force_stop_process(&state);
}

#[test]
fn stack_down_refuses_unverified_supervisor() {
    stack_down_refuses_reused_pid();
}

#[test]
fn stack_state_sanitizes_health_metadata() {
    let repository = lifecycle_workspace();
    let state = start_lifecycle_stack(repository.path());
    let contents = fs::read_to_string(lifecycle_state_path(repository.path())).unwrap();
    for sentinel in [
        "/health",
        "health-path-secret",
        "query-secret",
        "fragment-secret",
    ] {
        assert!(
            !contents.contains(sentinel),
            "persisted health sentinel {sentinel}"
        );
    }
    let value: serde_json::Value = serde_json::from_str(&contents).unwrap();
    assert!(value["status"]["bindings"][0]["health"].is_null());
    force_stop_process(&state);
}

#[test]
fn stack_crash_journal_is_incrementally_recoverable() {
    for stage in [
        "pending_journal",
        "launch_complete_before_gate",
        "supervisor_registered",
        "supervisor_gate_released",
        "workload_spawn_failure",
        "workload_spawn_before_record",
    ] {
        let repository = lifecycle_workspace();
        let manifest_path = repository.path().join("repobox.workspace.yml");
        let manifest = fs::read_to_string(&manifest_path).unwrap().replace(
            "trap 'exit 0' TERM INT; while :; do sleep 1; done",
            "touch workload.started; trap 'exit 0' TERM INT; while :; do sleep 1; done",
        );
        fs::write(manifest_path, manifest).unwrap();
        let output = crash_lifecycle_stack(repository.path(), stage);
        assert!(!output.status.success(), "crash stage {stage} succeeded");
        if stage != "workload_spawn_before_record" {
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(
                !repository.path().join("workload.started").exists(),
                "crash stage {stage} started an unauthorized workload"
            );
        }
        let path = lifecycle_state_path(repository.path());
        let value = fs::read(&path)
            .ok()
            .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap());
        if let Some(value) = value.as_ref() {
            assert_eq!(value["state_version"], 2);
            assert!(
                value["processes"].as_array().is_some(),
                "crash stage {stage} left unreadable state"
            );
            for process in value["processes"].as_array().unwrap() {
                if let Some(pid) = process["supervisor_pid"].as_u64() {
                    wait_for_process_exit(u32::try_from(pid).unwrap());
                }
            }
        }
        if stage == "pending_journal" {
            assert_eq!(value.unwrap()["processes"][0]["phase"], "pending");
        }
        let recovered = start_lifecycle_stack(repository.path());
        wait_for_path(&repository.path().join("workload.started"));
        let recovered_supervisor = persisted_pid(&recovered);
        lifecycle_command(repository.path())
            .args([
                "stack",
                "down",
                "--environment",
                STACK_TEST_ENVIRONMENT,
                "--yes",
                "--json",
                "--no-input",
            ])
            .assert()
            .success();
        wait_for_process_exit(recovered_supervisor);
        assert!(
            !path.exists(),
            "crash stage {stage} retained state after recovery"
        );
    }
}

#[test]
fn stack_partial_launch_failure_cleans_remaining_invocation_processes() {
    let repository = lifecycle_workspace();
    let manifest_path = repository.path().join("repobox.workspace.yml");
    let manifest = fs::read_to_string(&manifest_path)
        .unwrap()
        .replace(
            "trap 'exit 0' TERM INT; while :; do sleep 1; done",
            "echo $$ > api.pid; trap 'exit 0' TERM INT; while :; do sleep 1; done",
        )
        .replace(
            "state: {}",
            r"  broken:
    member: app
    role: http
    local:
      exec: [/definitely/missing/repobox-workload]
      url: http://127.0.0.1:18081
state: {}",
        );
    fs::write(&manifest_path, manifest).unwrap();

    let output = lifecycle_command(repository.path())
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--local",
            "api",
            "--local",
            "broken",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "partial launch unexpectedly succeeded"
    );

    let pid_path = repository.path().join("api.pid");
    assert!(
        pid_path.exists(),
        "surviving workload never started: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pid = fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    wait_for_process_exit(pid);
    assert!(
        !lifecycle_state_path(repository.path()).exists(),
        "partial launch cleanup retained the failed invocation journal\nstderr: {}\nstdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn stack_down_recovers_descendants_after_workload_exit() {
    let repository = lifecycle_workspace();
    let manifest_path = repository.path().join("repobox.workspace.yml");
    // Redirect `>` truncates before write; publish via rename so readers never see an empty pidfile.
    let manifest = fs::read_to_string(&manifest_path).unwrap().replace(
        "trap 'exit 0' TERM INT; while :; do sleep 1; done",
        "(trap '' TERM INT; while :; do sleep 1; done) & echo $! > descendant.pid.tmp && mv descendant.pid.tmp descendant.pid; wait",
    );
    fs::write(manifest_path, manifest).unwrap();
    let state = start_lifecycle_stack(repository.path());
    let supervisor = persisted_pid(&state);
    let workload = u32::try_from(state["processes"][0]["workload_pid"].as_u64().unwrap()).unwrap();
    let descendant_pid_path = repository.path().join("descendant.pid");
    wait_for_path(&descendant_pid_path);
    let descendant = fs::read_to_string(descendant_pid_path)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    assert!(process_exists(supervisor));
    assert!(process_exists(workload));
    assert!(process_exists(descendant));
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(workload).unwrap()),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    wait_for_process_exit(workload);
    assert!(
        process_exists(supervisor),
        "supervisor did not persist after workload exit"
    );
    assert!(
        process_exists(descendant),
        "descendant did not outlive its workload leader"
    );
    let status = lifecycle_command(repository.path())
        .args([
            "stack",
            "status",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(status.status.success());
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["data"]["bindings"][0]["health_state"], "unhealthy");
    let output = lifecycle_command(repository.path())
        .args([
            "stack",
            "down",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    wait_for_process_exit(supervisor);
    wait_for_process_exit(descendant);
}

#[test]
fn stack_url_json_reads_sanitized_snapshot() {
    let repository = lifecycle_workspace();
    let state = start_lifecycle_stack(repository.path());
    let output = lifecycle_command(repository.path())
        .args(["stack", "url", "--json", "--no-input"])
        .output()
        .unwrap();
    force_stop_process(&state);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["command"], "stack url");
    assert_eq!(value["data"]["urls"], serde_json::json!({}));
}

const IMAGE_DIGEST: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn image_workspace() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let manifest = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/neura-workspace/repobox.workspace.yml"),
    )
    .unwrap()
    .replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    image:\n      registry: ghcr.io\n      repository: platform/api\n      digest: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n    publishes:\n",
        1,
    );
    fs::write(
        directory.path().join("repobox.workspace.yml"),
        with_local_frontend_member(&manifest, directory.path()),
    )
    .unwrap();
    directory
}

fn image_command(repository: &Path) -> Command {
    let mut command = isolated_command(repository);
    command
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE");
    command
}

fn install_image_inspect_shim(repository: &Path, baked_env: &str) {
    let bin = repository.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
if [ "$1" = "buildx" ] && [ "$2" = "imagetools" ]; then
  case " $* " in
    *" --raw "*)
      printf '%s\n' '{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:deadbeef","size":1}},"layers":[]}}'
      exit 0
      ;;
    *"{{{{json .Image}}}}"*)
      printf '%s\n' '{baked_env}'
      exit 0
      ;;
  esac
  printf '%s\n' '{IMAGE_DIGEST}'
  exit 0
fi
exit 1
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
}

fn jsonl_events(stdout: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[test]
fn image_mode_refused_for_stateful_bindings() {
    let workspace = image_workspace();
    let output = image_command(workspace.path())
        .args([
            "stack",
            "up",
            "--environment",
            "feature/image",
            "--image",
            "postgres",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "image_mode_illegal_for_state");
}

#[test]
fn image_dry_run_plan_pins_a_digest() {
    let workspace = image_workspace();
    let output = image_command(workspace.path())
        .args([
            "stack",
            "up",
            "--environment",
            "feature/image",
            "--image",
            "api",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = jsonl_events(&output.stdout);
    let plan = events
        .iter()
        .find(|event| event["event"] == "plan")
        .expect("plan event");
    let api = plan["data"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|binding| binding["name"] == "api")
        .expect("api binding");
    assert_eq!(api["mode"], "image");
    assert_eq!(api["image_digest"], IMAGE_DIGEST);
    assert!(!api["image_digest"].as_str().unwrap().contains(":preprod"));
    let pull = plan["data"]["provider_calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|call| call["provider"] == "registry" && call["action"] == "pull")
        .expect("registry pull");
    assert_eq!(
        pull["resource"],
        format!("ghcr.io/platform/api@{IMAGE_DIGEST}")
    );
    assert!(
        pull["resource"].as_str().unwrap().contains("@sha256:"),
        "plan must pin a digest, never a floating tag"
    );
}

#[test]
fn image_build_arg_mismatch_names_the_variable() {
    let workspace = image_workspace();
    let manifest_path = workspace.path().join("repobox.workspace.yml");
    let manifest = fs::read_to_string(&manifest_path).unwrap().replacen(
        "    image:\n      registry: ghcr.io\n",
        "    env:\n      NEXT_PUBLIC_APP_URL: { value: \"https://local.example\", build_arg: true }\n    image:\n      registry: ghcr.io\n",
        1,
    );
    fs::write(&manifest_path, manifest).unwrap();
    install_image_inspect_shim(
        workspace.path(),
        r#"{"config":{"Env":["NEXT_PUBLIC_APP_URL=https://baked.example"]}}"#,
    );
    let output = image_command(workspace.path())
        .args([
            "stack",
            "up",
            "--environment",
            "feature/image",
            "--image",
            "api",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "image_build_arg_mismatch");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("NEXT_PUBLIC_APP_URL"),
        "mismatch must name the variable: {message}"
    );
    assert!(
        message.contains("resolved to"),
        "must compare resolved vs baked config, not skip or treat --raw as config: {message}"
    );
}

#[test]
fn image_build_arg_missing_baked_value_is_refused() {
    let workspace = image_workspace();
    let manifest_path = workspace.path().join("repobox.workspace.yml");
    let manifest = fs::read_to_string(&manifest_path).unwrap().replacen(
        "    image:\n      registry: ghcr.io\n",
        "    env:\n      NEXT_PUBLIC_APP_URL: { value: \"https://local.example\", build_arg: true }\n    image:\n      registry: ghcr.io\n",
        1,
    );
    fs::write(&manifest_path, manifest).unwrap();
    install_image_inspect_shim(
        workspace.path(),
        r#"{"architecture":"amd64","config":{"Env":["PATH=/usr/bin"],"Labels":{}}}"#,
    );
    let output = image_command(workspace.path())
        .args([
            "stack",
            "up",
            "--environment",
            "feature/image",
            "--image",
            "api",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "image_build_arg_mismatch");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("NEXT_PUBLIC_APP_URL"),
        "missing baked value must name the variable: {message}"
    );
}

fn image_start_workspace() -> tempfile::TempDir {
    image_start_workspace_with("", "", r#"{"config":{"Env":[]}}"#)
}

/// Build a real `stack up` workspace whose `api` binding is image-mode.
///
/// `api_env` is an already-indented YAML block appended under `api`,
/// `extra_bindings` adds sibling bindings, and `baked_image_json` is what the
/// `docker buildx imagetools inspect --format '{{json .Image}}'` shim returns.
fn image_start_workspace_with(
    api_env: &str,
    extra_bindings: &str,
    baked_image_json: &str,
) -> tempfile::TempDir {
    let repository = tempfile::tempdir().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["-c", "init.defaultBranch=main", "init"])
            .current_dir(repository.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args(["checkout", "-b", STACK_TEST_ENVIRONMENT])
            .current_dir(repository.path())
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(repository.path().join("bin")).unwrap();
    let infisical = repository.path().join("bin/infisical");
    fs::write(
        &infisical,
        "#!/bin/sh\nprintf 'BUNDLE_VALUE=bundle-secret\\0'\n",
    )
    .unwrap();
    fs::set_permissions(&infisical, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        repository.path().join("repobox.workspace.yml"),
        format!(
            r#"version: 1
workspace:
  id: {STACK_TEST_WORKSPACE_ID}
  name: image-start-test
members:
  - name: app
    repo: abhirupghosh/image-start-test
    path: .
    git: {{ base_branch: main }}
data:
  base_environment: preprod
bindings:
  api:
    member: app
    role: http
    local:
      exec: [true]
      url: "http://127.0.0.1:18080"
      health: /health
    image:
      registry: ghcr.io
      repository: platform/api
      digest: {IMAGE_DIGEST}
    publishes:
      API_URL: "{{url}}"
{api_env}{extra_bindings}state: {{}}
secrets:
  source: infisical
  paths: {{ backend: /api, frontend: /frontend, tooling: /repobox }}
  generated_stable: []
  overrides: {{}}
"#
        ),
    )
    .unwrap();
    let docker = repository.path().join("bin/docker");
    fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
log="$PWD/docker-argv.log"
printf '%s\n' "$*" >> "$log"
if [ "$1" = "buildx" ] && [ "$2" = "imagetools" ]; then
  case " $* " in
    *" --raw "*)
      printf '%s\n' '{{"schemaVersion":2,"config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:deadbeef","size":1}}}}'
      exit 0
      ;;
    *"{{{{json .Image}}}}"*)
      printf '%s\n' '__BAKED_IMAGE_JSON__'
      exit 0
      ;;
  esac
  printf '%s\n' '{IMAGE_DIGEST}'
  exit 0
fi
if [ "$1" = "compose" ]; then
  previous=""
  for argument in "$@"; do
    if [ "$previous" = "-f" ] && [ "$argument" = "-" ]; then
      cat > "$PWD/compose-stdin.yml"
      break
    fi
    previous="$argument"
  done
  exit 0
fi
exit 1
"#
        )
        .replace("__BAKED_IMAGE_JSON__", baked_image_json),
    )
    .unwrap();
    fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
    repository
}

#[test]
fn image_start_injects_digest_pinned_compose_service() {
    let workspace = image_start_workspace();
    let output = isolated_command(workspace.path())
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE")
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--image",
            "api",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let argv = fs::read_to_string(workspace.path().join("docker-argv.log"))
        .expect("start path must invoke docker compose");
    assert!(
        argv.lines()
            .any(|line| line.contains("compose") && line.contains("up")),
        "BindingMode::Image must start compose, not skip launch: {argv}"
    );
    let stdin = fs::read_to_string(workspace.path().join("compose-stdin.yml"))
        .expect("compose start must receive a generated project");
    assert!(
        stdin.contains(&format!("ghcr.io/platform/api@{IMAGE_DIGEST}")),
        "compose project must run image@digest: {stdin}"
    );
    assert!(
        !stdin.contains("build:"),
        "image binding must not emit a build key: {stdin}"
    );
}

/// The manifest-only audit runs before the workspace master key is fetched and
/// before `{url}` templates are expanded, so it must not refuse a binding whose
/// build args are generated or templated — the resolved audit compares those.
#[test]
fn image_dry_run_tolerates_generated_and_templated_build_args() {
    let workspace = image_workspace();
    let manifest_path = workspace.path().join("repobox.workspace.yml");
    let manifest = fs::read_to_string(&manifest_path).unwrap().replacen(
        "    image:\n      registry: ghcr.io\n",
        concat!(
            "    env:\n",
            "      TEMPLATED_URL: { value: \"{url}/callback\", build_arg: true }\n",
            "      GENERATED_KEY: { generated: { stable_per_environment: true, bytes: 32 }, build_arg: true }\n",
            "      UNSOURCED_FLAG: { build_arg: true }\n",
            "    image:\n      registry: ghcr.io\n",
        ),
        1,
    );
    fs::write(&manifest_path, manifest).unwrap();
    install_image_inspect_shim(
        workspace.path(),
        r#"{"config":{"Env":["TEMPLATED_URL=http://127.0.0.1:8000/callback","GENERATED_KEY=baked","UNSOURCED_FLAG=true"]}}"#,
    );
    let output = image_command(workspace.path())
        .args([
            "stack",
            "up",
            "--environment",
            "feature/image",
            "--image",
            "api",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "the manifest audit must not demand a master key or compare a raw template: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = jsonl_events(&output.stdout);
    let plan = events
        .iter()
        .find(|event| event["event"] == "plan")
        .expect("plan event");
    let api = plan["data"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|binding| binding["name"] == "api")
        .expect("api binding");
    assert_eq!(api["image_digest"], IMAGE_DIGEST);
}

/// A declared `build_arg` that resolves to nothing cannot be proven equal to
/// what the image baked, so the start path refuses instead of launching the
/// pinned image unverified.
#[test]
fn image_start_refuses_a_build_arg_with_no_resolved_value() {
    let workspace = image_start_workspace_with(
        "    env:\n      UNSOURCED_FLAG: { build_arg: true }\n",
        "",
        r#"{"config":{"Env":["UNSOURCED_FLAG=true"]}}"#,
    );
    let output = isolated_command(workspace.path())
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE")
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--image",
            "api",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let error: serde_json::Value = serde_json::from_slice(
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .next_back()
            .unwrap_or_default()
            .as_bytes(),
    )
    .expect("json error envelope");
    assert_eq!(error["error"]["code"], "image_build_arg_mismatch");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UNSOURCED_FLAG"),
        "refusal must name the variable: {error}"
    );
    let argv = fs::read_to_string(workspace.path().join("docker-argv.log")).unwrap_or_default();
    assert!(
        !argv
            .lines()
            .any(|line| line.contains("compose") && line.contains(" up")),
        "an unverified build_arg must be refused before compose starts: {argv}"
    );
}

fn start_detached_image_stack(workspace: &Path) {
    let output = isolated_command(workspace)
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE")
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--image",
            "api",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `stack down` stops the detached image container recorded in the state.
#[test]
fn image_down_stops_the_detached_container() {
    let workspace = image_start_workspace();
    start_detached_image_stack(workspace.path());
    fs::write(workspace.path().join("docker-argv.log"), "").unwrap();
    let output = isolated_command(workspace.path())
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .args([
            "stack",
            "down",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let argv = fs::read_to_string(workspace.path().join("docker-argv.log")).unwrap_or_default();
    assert!(
        argv.lines()
            .any(|line| line.contains("compose") && line.contains(" stop")),
        "stack down must stop the pinned container: {argv}"
    );
    assert!(
        !lifecycle_state_path(workspace.path()).exists(),
        "a successful stack down clears the stack state"
    );
}

/// An image-backed stack owns containers that no supervisor represents, so a
/// second `stack up` must not treat "no registered processes" as "nothing is
/// running" and drop the journal that is the container's only record.
#[test]
fn image_second_up_refuses_to_orphan_a_detached_container() {
    let workspace = image_start_workspace();
    start_detached_image_stack(workspace.path());
    let state_path = lifecycle_state_path(workspace.path());
    assert!(state_path.exists(), "detached start must journal its stack");

    let output = isolated_command(workspace.path())
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE")
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--image",
            "api",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a second start must not silently orphan the running container"
    );
    let error: serde_json::Value = serde_json::from_slice(
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .next_back()
            .unwrap_or_default()
            .as_bytes(),
    )
    .expect("json error envelope");
    assert_eq!(error["error"]["code"], "stack_state_invalid");
    assert!(
        state_path.exists(),
        "the refusal must keep the journal that can still stop the container"
    );

    // The refusal is recoverable: `stack down` stops the container and clears
    // the state, so the stack can be started again.
    let down = isolated_command(workspace.path())
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .args([
            "stack",
            "down",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        down.status.success(),
        "{}",
        String::from_utf8_lossy(&down.stderr)
    );
    assert!(!state_path.exists());
}

/// If the manifest stops describing a running image binding, `stack down` must
/// refuse rather than report success over a container it can no longer stop —
/// and it must keep the stack state so a restored manifest can still stop it.
#[test]
fn image_down_refuses_when_the_manifest_drops_the_image_block() {
    let workspace = image_start_workspace();
    start_detached_image_stack(workspace.path());
    let manifest_path = workspace.path().join("repobox.workspace.yml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    let drifted = manifest
        .lines()
        .filter(|line| {
            !(line.trim_start().starts_with("image:")
                || line.trim_start().starts_with("registry:")
                || line.trim_start().starts_with("repository:")
                || line.trim_start().starts_with("digest:"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&manifest_path, format!("{drifted}\n")).unwrap();
    fs::write(workspace.path().join("docker-argv.log"), "").unwrap();
    let output = isolated_command(workspace.path())
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .args([
            "stack",
            "down",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    let error: serde_json::Value = serde_json::from_slice(
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .next_back()
            .unwrap_or_default()
            .as_bytes(),
    )
    .expect("json error envelope");
    assert_eq!(error["error"]["code"], "image_reference_incomplete");
    assert!(
        error["error"]["message"].as_str().unwrap().contains("api"),
        "the refusal must name the binding: {error}"
    );
    assert!(
        lifecycle_state_path(workspace.path()).exists(),
        "the stack state must survive so the container can still be stopped"
    );
}

/// A foreground `stack up` owns the image container it started: when the run
/// ends, that exact Compose project is stopped rather than left behind.
#[test]
fn image_foreground_start_stops_the_container_it_started() {
    let workspace = image_start_workspace();
    let output = isolated_command(workspace.path())
        .env("REPOBOX_ENV", STACK_TEST_ENVIRONMENT)
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE")
        .args([
            "stack",
            "up",
            "--environment",
            STACK_TEST_ENVIRONMENT,
            "--image",
            "api",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let argv = fs::read_to_string(workspace.path().join("docker-argv.log"))
        .expect("start path must invoke docker compose");
    let started = argv
        .lines()
        .find(|line| line.contains("compose") && line.contains(" up"))
        .expect("the image container must start");
    let stopped = argv
        .lines()
        .find(|line| line.contains("compose") && line.contains(" stop"))
        .expect("the image container must be stopped by the same run");
    let project = started
        .split_whitespace()
        .skip_while(|argument| *argument != "-p")
        .nth(1)
        .expect("compose project name");
    assert!(
        stopped.contains(project),
        "the stop must target the started project `{project}`: {argv}"
    );
}
