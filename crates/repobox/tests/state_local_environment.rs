//! End-to-end contract for a local state container: the inputs it is given, the
//! readiness it is held to, and the failure it is allowed to hide (none).
//!
//! Declared inputs reach the container as *bare names* in the generated Compose
//! file and as *values* in the environment of the Compose process — either half
//! alone is useless. A started container must then answer on its published port
//! before any code binding is launched against it.

#![cfg(unix)]

use std::fs;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;

use assert_cmd::Command;

const WORKSPACE_ID: &str = "2f3d5b41-6c0a-4d3e-9d1c-77b3a1f9c284";
const ENVIRONMENT: &str = "feature/state-local-env";
const INPUT_NAME: &str = "LOCAL_STATE_INPUT";
const INPUT_VALUE: &str = "declared-by-the-manifest";

/// Records every argv, captures the transient project Compose is fed on stdin,
/// and reports the declared input's value *as this process received it*, which
/// is the only way the value can reach a container from a name-only file.
const DOCKER_SHIM: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$PWD/docker-argv.log"
if [ "$1" != compose ]; then
  exit 0
fi
printf '%s|%s\n' "$*" "${LOCAL_STATE_INPUT-<unset>}" >> "$PWD/docker-env.log"
previous=""
for argument in "$@"; do
  if [ "$previous" = "-f" ] && [ "$argument" = "-" ]; then
    cat > "$PWD/compose-stdin.yml"
    break
  fi
  previous="$argument"
done
case " $* " in
  *" config --format json "*)
    printf '{"name":"fixture","services":{"redis":{"image":"redis:8-alpine","environment":{"LOCAL_STATE_INPUT":"%s"}}}}\n' "${LOCAL_STATE_INPUT-}"
    ;;
esac
exit 0
"#;

/// Stand in for a container that has bound its published port and is serving:
/// it accepts and *keeps* every connection, which is what readiness looks like
/// from the outside.
fn serving_peer() -> u16 {
    peer(true)
}

/// Stand in for a container whose port is published but which is not yet (or
/// never) serving: Docker's proxy accepts, then the connection is dropped.
fn accepting_but_dead_peer() -> u16 {
    peer(false)
}

fn peer(keep_connections: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback peer");
    let port = listener.local_addr().expect("peer address").port();
    thread::spawn(move || {
        let mut open: Vec<TcpStream> = Vec::new();
        for stream in listener.incoming().flatten() {
            if keep_connections {
                open.push(stream);
            } else {
                drop(stream);
            }
        }
    });
    port
}

fn manifest(host_port: u16, local_extra: &str) -> String {
    format!(
        r#"version: 1
workspace:
  id: {WORKSPACE_ID}
  name: state-local-env
members:
  - name: app
    repo: abhirupghosh/state-local-env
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
      url: http://127.0.0.1:18080
    consumes: [redis]
state:
  redis:
    default_mode: local
    local:
      image: redis:8-alpine
      host_port: {host_port}
      container_port: 6379
      command: [redis-server]
{local_extra}    env: {{ REDIS_URL: url }}
secrets:
  source: infisical
  paths: {{ backend: /api, frontend: /frontend, tooling: /repobox }}
  generated_stable: []
  overrides: {{}}
"#
    )
}

fn workspace(host_port: u16, local_extra: &str) -> tempfile::TempDir {
    let repository = tempfile::tempdir().expect("create workspace fixture");
    for arguments in [
        vec!["-c", "init.defaultBranch=main", "init"],
        vec!["checkout", "-b", ENVIRONMENT],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(&arguments)
                .current_dir(repository.path())
                .status()
                .expect("run git")
                .success()
        );
    }
    fs::write(
        repository.path().join("repobox.workspace.yml"),
        manifest(host_port, local_extra),
    )
    .expect("write workspace manifest");

    let binaries = repository.path().join("bin");
    fs::create_dir(&binaries).expect("create shim directory");
    for (name, script) in [
        (
            "infisical",
            "#!/bin/sh\nprintf 'BUNDLE_VALUE=bundle-secret\\0'\n",
        ),
        ("docker", DOCKER_SHIM),
    ] {
        let path = binaries.join(name);
        fs::write(&path, script).expect("write shim");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("mark shim executable");
    }
    repository
}

/// A workspace whose local state is already answering, which is the ordinary
/// case every assertion about generation and argv needs.
fn serving_workspace(local_extra: &str) -> tempfile::TempDir {
    workspace(serving_peer(), local_extra)
}

fn declared_input() -> String {
    format!("      environment: {{ {INPUT_NAME}: {INPUT_VALUE} }}\n")
}

fn command(repository: &Path) -> Command {
    let mut command = Command::cargo_bin("repobox").expect("repobox binary");
    command
        .current_dir(repository)
        .env(
            "PATH",
            format!(
                "{}:{}",
                repository.join("bin").display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("HOME", repository.join(".test-home"))
        .env("XDG_CONFIG_HOME", repository.join(".test-xdg/config"))
        .env("XDG_STATE_HOME", repository.join(".test-xdg/state"))
        .env("XDG_CACHE_HOME", repository.join(".test-xdg/cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env("REPOBOX_ENV", ENVIRONMENT)
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("REPOBOX_IMAGE")
        // Proving the value travels with the Compose invocation requires it to
        // be absent from the test process that launches Repobox.
        .env_remove(INPUT_NAME);
    command
}

fn stack_up(repository: &Path) -> std::process::Output {
    command(repository)
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "api",
            "--local",
            "redis",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run stack up")
}

fn started_stack(repository: &Path) {
    let output = stack_up(repository);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = command(repository)
        .args([
            "stack",
            "down",
            "--environment",
            ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ])
        .output();
}

fn find_generated_compose(directory: &Path) -> PathBuf {
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .file_name()
                .is_some_and(|name| name == "compose.generated.yml")
            {
                return path;
            }
        }
    }
    panic!(
        "stack up did not write a generated Compose project under {}",
        directory.display()
    );
}

fn generated_compose(directory: &Path) -> String {
    fs::read_to_string(find_generated_compose(directory)).expect("read generated Compose project")
}

fn compose_invocations(directory: &Path) -> String {
    fs::read_to_string(directory.join("docker-env.log"))
        .expect("stack up must invoke docker compose")
}

fn up_invocations(directory: &Path) -> Vec<String> {
    let invocations = compose_invocations(directory);
    let started = invocations
        .lines()
        .filter(|line| {
            line.split('|')
                .next()
                .is_some_and(|argv| argv.contains(" up "))
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(
        !started.is_empty(),
        "no compose up invocation: {invocations}"
    );
    started
}

#[test]
fn declared_container_inputs_reach_compose_as_names_on_disk_and_values_in_its_environment() {
    let repository = serving_workspace(&declared_input());
    started_stack(repository.path());

    let generated = generated_compose(repository.path());
    assert!(
        generated.contains(&format!("- {INPUT_NAME}")),
        "generated project must list the bare name: {generated}"
    );
    assert!(
        !generated.contains(INPUT_VALUE),
        "generated project must never carry the value: {generated}"
    );

    for invocation in up_invocations(repository.path()) {
        assert!(
            invocation.ends_with(&format!("|{INPUT_VALUE}")),
            "compose up ran without the declared value in its environment: {invocation}"
        );
    }
}

#[test]
fn an_absent_environment_block_leaves_the_generated_project_byte_for_byte_unchanged() {
    // One peer for both fixtures: a byte-for-byte comparison cannot tolerate
    // two different published ports.
    let port = serving_peer();
    let declared = workspace(port, &declared_input());
    let absent = workspace(port, "");
    started_stack(declared.path());
    started_stack(absent.path());

    let with_block = generated_compose(declared.path());
    let without_block = generated_compose(absent.path());
    assert_eq!(
        without_block,
        with_block.replace(&format!("    environment:\n    - {INPUT_NAME}\n"), ""),
        "an absent environment block must add nothing but the environment list"
    );
    assert!(!without_block.contains("environment"));

    for invocation in compose_invocations(absent.path()).lines() {
        assert!(
            invocation.ends_with("|<unset>"),
            "an absent environment block must leave the Compose process environment alone: {invocation}"
        );
    }
}

#[test]
fn the_generated_project_is_started_with_a_bounded_wait() {
    let repository = serving_workspace("");
    started_stack(repository.path());

    for invocation in up_invocations(repository.path()) {
        // Without `--wait`, Compose exits 0 having only *created* the
        // containers, so a container that dies during boot reports success.
        assert!(
            invocation.contains("--wait"),
            "generated project started without --wait: {invocation}"
        );
        assert!(
            invocation.contains("--wait-timeout"),
            "an unbounded --wait would hang stack up on a healthcheck that never passes: {invocation}"
        );
    }
}

#[test]
fn a_declared_healthcheck_reaches_the_generated_project_in_composes_own_units() {
    let repository = serving_workspace(concat!(
        "      healthcheck:\n",
        "        test: [CMD-SHELL, \"redis-cli ping | grep -q PONG\"]\n",
        "        interval_seconds: 2\n",
        "        timeout_seconds: 3\n",
        "        retries: 15\n",
    ));
    started_stack(repository.path());

    let generated = generated_compose(repository.path());
    for expected in [
        "healthcheck:",
        "- CMD-SHELL",
        "- redis-cli ping | grep -q PONG",
        "interval: 2s",
        "timeout: 3s",
        "retries: 15",
    ] {
        assert!(
            generated.contains(expected),
            "missing {expected}: {generated}"
        );
    }
    // Undeclared fields fall through to Compose's own defaults rather than
    // being materialized as something the manifest never said.
    assert!(!generated.contains("start_period"), "{generated}");
}

#[test]
fn a_state_that_is_running_but_not_answering_fails_the_stack_rather_than_launching_code() {
    let repository = workspace(accepting_but_dead_peer(), "");
    let output = command(repository.path())
        .env("REPOBOX_TEST_LOCAL_STATE_READY_SECONDS", "1")
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "api",
            "--local",
            "redis",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run stack up");

    assert!(
        !output.status.success(),
        "a state that never answers must fail the stack: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let envelope: serde_json::Value = stderr
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .find(|value: &serde_json::Value| value.get("error").is_some())
        .unwrap_or_else(|| panic!("JSON error envelope: {stderr}"));
    assert_eq!(envelope["error"]["code"], "local_state_not_ready");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("`redis`")),
        "the refusal must name the state that never answered: {envelope}"
    );

    // The code binding must not have been launched against the dead state.
    assert!(
        !stderr.contains("process_started"),
        "code bindings were launched into an unready stack: {stderr}"
    );
}

/// Guards the probe itself against the trap it exists to avoid: on Docker a
/// published port accepts immediately, so "connect succeeded" is not readiness.
#[test]
fn a_bare_connect_to_the_dead_peer_succeeds_which_is_why_the_probe_reads_too() {
    let port = accepting_but_dead_peer();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect must succeed");
    let mut byte = [0_u8; 1];
    assert_eq!(
        stream.read(&mut byte).ok(),
        Some(0),
        "the dead peer must accept and then hang up"
    );
}
