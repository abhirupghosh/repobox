//! End-to-end proof of the two halves of `state.*.local.environment`.
//!
//! A local state container gets its declared inputs as *bare names* in the
//! generated Compose file and as *values* in the environment of the Compose
//! process. Either half alone is useless: names with no value resolve to
//! empty, and values with no name never reach the container.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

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

fn manifest(local_environment: &str) -> String {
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
      host_port: 16379
      container_port: 6379
      command: [redis-server]
{local_environment}    env: {{ REDIS_URL: url }}
secrets:
  source: infisical
  paths: {{ backend: /api, frontend: /frontend, tooling: /repobox }}
  generated_stable: []
  overrides: {{}}
"#
    )
}

fn workspace(local_environment: &str) -> tempfile::TempDir {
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
        manifest(local_environment),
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

fn stack_down(repository: &Path) {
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

#[test]
fn declared_container_inputs_reach_compose_as_names_on_disk_and_values_in_its_environment() {
    let repository = workspace(&format!(
        "      environment: {{ {INPUT_NAME}: {INPUT_VALUE} }}\n"
    ));
    let output = stack_up(repository.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stack_down(repository.path());

    let generated = fs::read_to_string(find_generated_compose(repository.path()))
        .expect("read generated Compose project");
    assert!(
        generated.contains(&format!("- {INPUT_NAME}")),
        "generated project must list the bare name: {generated}"
    );
    assert!(
        !generated.contains(INPUT_VALUE),
        "generated project must never carry the value: {generated}"
    );

    let invocations = fs::read_to_string(repository.path().join("docker-env.log"))
        .expect("stack up must invoke docker compose");
    let started = invocations
        .lines()
        .filter(|line| {
            line.split('|')
                .next()
                .is_some_and(|argv| argv.contains(" up "))
        })
        .collect::<Vec<_>>();
    assert!(
        !started.is_empty(),
        "no compose up invocation: {invocations}"
    );
    for invocation in started {
        assert!(
            invocation.ends_with(&format!("|{INPUT_VALUE}")),
            "compose up ran without the declared value in its environment: {invocation}"
        );
    }
}

#[test]
fn an_absent_environment_block_leaves_the_generated_project_byte_for_byte_unchanged() {
    let declared = workspace(&format!(
        "      environment: {{ {INPUT_NAME}: {INPUT_VALUE} }}\n"
    ));
    let absent = workspace("");
    for repository in [declared.path(), absent.path()] {
        let output = stack_up(repository);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stack_down(repository);
    }

    let with_block = fs::read_to_string(find_generated_compose(declared.path())).unwrap();
    let without_block = fs::read_to_string(find_generated_compose(absent.path())).unwrap();
    assert_eq!(
        without_block,
        with_block.replace(&format!("    environment:\n    - {INPUT_NAME}\n"), ""),
        "an absent environment block must add nothing but the environment list"
    );
    assert!(!without_block.contains("environment"));

    let invocations = fs::read_to_string(absent.path().join("docker-env.log")).unwrap();
    for invocation in invocations.lines() {
        assert!(
            invocation.ends_with("|<unset>"),
            "an absent environment block must leave the Compose process environment alone: {invocation}"
        );
    }
}
