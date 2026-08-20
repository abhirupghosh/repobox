use std::fs;

use assert_cmd::Command;
use serde_json::Value;

const ENVIRONMENT: &str = "feature/state-reachability";

fn manifest(web_consumes: &str, redis_local: &str) -> String {
    format!(
        r#"version: 1
workspace:
  id: 3b92272d-486d-4258-ab7a-859b93105f58
  name: state-reachability
members:
  - name: app
    repo: abhirupghosh/state-reachability
    path: .
    git: {{ base_branch: main }}
data:
  base_environment: preprod
bindings:
  api:
    member: app
    role: http
    shared: {{ url: https://api.preprod.abhirupghosh.com }}
  web:
    member: app
    role: http
    local: {{ exec: [sh, -c, "exit 0"] }}
    consumes: [{web_consumes}]
state:
  redis:
    default_mode: local
    local: {redis_local}
    env: {{ REDIS_URL: url }}
    namespace_env: REDIS_KEY_PREFIX
  temporal:
    default_mode: local
    local: {{ image: temporalio/temporal:latest, host_port: 17233, container_port: 7233, command: [server, start-dev] }}
    env: {{ NEURA_TEMPORAL_HOST: hostport }}
  nats:
    default_mode: local
    local: {{ image: nats:2.12-alpine, host_port: 16222, container_port: 4222, command: [--jetstream] }}
    env: {{ NEURA_NATS_URL: url }}
secrets:
  source: infisical
  paths: {{ backend: /api, frontend: /frontend, tooling: /repobox }}
  generated_stable: []
  overrides: {{}}
"#
    )
}

fn command(raw_manifest: &str) -> (tempfile::TempDir, Command) {
    let directory = tempfile::tempdir().expect("create reachability fixture");
    fs::create_dir_all(directory.path().join(".git")).expect("create git metadata");
    fs::write(
        directory.path().join(".git/HEAD"),
        format!("ref: refs/heads/{ENVIRONMENT}\n"),
    )
    .expect("write git head");
    fs::write(directory.path().join("repobox.workspace.yml"), raw_manifest)
        .expect("write workspace manifest");

    let mut command = Command::cargo_bin("repobox").expect("repobox binary");
    command
        .current_dir(directory.path())
        .env("HOME", directory.path().join("home"))
        .env("XDG_CONFIG_HOME", directory.path().join("xdg/config"))
        .env("XDG_STATE_HOME", directory.path().join("xdg/state"))
        .env("XDG_CACHE_HOME", directory.path().join("xdg/cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env_remove("REPOBOX_ENV")
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH");
    (directory, command)
}

#[test]
fn cli_web_local_api_shared_reports_zero_state_without_implicit_edges() {
    let raw = manifest(
        "api",
        "{ image: redis:8-alpine, host_port: 16379, container_port: 6379, command: [redis-server] }",
    );
    let (_directory, mut command) = command(&raw);
    let output = command
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "web",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run dry-run stack plan");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelopes = String::from_utf8(output.stdout)
        .expect("UTF-8 JSON stream")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON stream envelope"))
        .collect::<Vec<_>>();
    let plan = envelopes
        .iter()
        .map(|envelope| &envelope["data"])
        .find(|data| data.get("provider_calls").is_some())
        .expect("stack plan envelope");
    assert_eq!(plan["provider_calls"], serde_json::json!([]));
    assert_eq!(plan["warnings"], serde_json::json!([]));
    assert_eq!(plan["isolation"]["namespace_env"], serde_json::json!({}));
    let environment_names = plan["environment_variables"]
        .as_array()
        .expect("environment variable plan")
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect::<Vec<_>>();
    for forbidden in [
        "REDIS_URL",
        "REDIS_KEY_PREFIX",
        "NEURA_TEMPORAL_HOST",
        "NEURA_NATS_URL",
    ] {
        assert!(!environment_names.contains(&forbidden), "found {forbidden}");
    }
}

#[test]
fn cli_incomplete_reachable_state_fails_before_secret_or_runtime_error() {
    let raw = manifest("redis", "{}");
    let (_directory, mut command) = command(&raw);
    let output = command
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "web",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run invalid dry-run stack plan");
    assert_eq!(output.status.code(), Some(2));
    let envelope: Value = serde_json::from_slice(&output.stderr).expect("JSON error envelope");
    assert_eq!(envelope["error"]["kind"], "usage");
    assert_eq!(envelope["error"]["code"], "workspace_manifest_invalid");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("reachable local state binding `redis`"))
    );
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    assert!(!stderr.contains("infisical"));
    assert!(!stderr.contains("secret_bundle"));
    assert!(!stderr.contains("runtime_failed"));
}

/// Run a `--dry-run` plan for a manifest whose `redis` local recipe is the
/// given literal, and return the refusal envelope it must produce.
fn refused_redis_local(redis_local: &str) -> Value {
    let (_directory, mut command) = command(&manifest("redis", redis_local));
    let output = command
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "web",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run dry-run stack plan");
    assert_eq!(output.status.code(), Some(2));
    serde_json::from_slice(&output.stderr).expect("JSON error envelope")
}

const COMPLETE_REDIS: &str =
    "image: redis:8-alpine, host_port: 16379, container_port: 6379, command: [redis-server]";

#[test]
fn a_container_input_that_is_not_a_bare_name_is_refused_without_echoing_it() {
    let envelope = refused_redis_local(&format!(
        "{{ {COMPLETE_REDIS}, environment: {{ \"REDIS_PASSWORD=leaked-value\": ignored }} }}"
    ));
    assert_eq!(envelope["error"]["code"], "workspace_manifest_invalid");
    let message = envelope["error"]["message"].as_str().expect("message");
    assert!(message.contains("local state binding `redis`"), "{message}");
    assert!(
        message.contains("bare environment-variable name"),
        "{message}"
    );
    // A `KEY=value` name carries a value; echoing the rejected text would put
    // that value in the error envelope and in every log that carries it.
    assert!(
        !String::from_utf8_lossy(&serde_json::to_vec(&envelope).unwrap()).contains("leaked-value")
    );
}

/// A declared input joins the environment of the `docker compose` process, and
/// the Docker CLI reads that environment as its own configuration before any
/// container does. Worse, the ownership and cleanup commands do not receive the
/// map, so a redirected `up` would create containers on a daemon that
/// `docker container ls`/`rm` never inspects.
#[test]
fn a_container_input_that_configures_the_docker_client_is_refused() {
    for name in [
        "DOCKER_HOST",
        "DOCKER_CONTEXT",
        "DOCKER_CONFIG",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CERT_PATH",
        "COMPOSE_FILE",
        "COMPOSE_PROJECT_NAME",
        "COMPOSE_PROFILES",
        // Not a control variable anyone has to have heard of: the guard is a
        // prefix, so a name Docker adds after this test was written is covered
        // without anybody remembering to extend a list.
        "COMPOSE_SOMETHING_INVENTED_LATER",
    ] {
        let envelope = refused_redis_local(&format!(
            "{{ {COMPLETE_REDIS}, environment: {{ {name}: somewhere-else }} }}"
        ));
        assert_eq!(envelope["error"]["code"], "workspace_manifest_invalid");
        let message = envelope["error"]["message"].as_str().expect("message");
        assert!(
            message.contains(&format!("container input `{name}`")),
            "{message}"
        );
        assert!(
            message.contains("configures the container runtime client"),
            "{message}"
        );
        assert!(message.contains("`redis`"), "{message}");
    }
}

/// The guard is on the exact prefixes Docker reads, so it must not swallow an
/// ordinary container input that merely mentions them.
#[test]
fn a_container_input_that_only_resembles_a_docker_control_name_is_accepted() {
    let raw = manifest(
        "redis",
        &format!(
            "{{ {COMPLETE_REDIS}, environment: {{ DOCKERIZED: \"1\", MY_DOCKER_HOST: internal, docker_host: lowercase-is-not-read-by-docker }} }}"
        ),
    );
    let (_directory, mut command) = command(&raw);
    let output = command
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "web",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run dry-run stack plan");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_container_input_with_an_empty_value_is_refused() {
    let envelope = refused_redis_local(&format!(
        "{{ {COMPLETE_REDIS}, environment: {{ REDIS_ARGS: \"  \" }} }}"
    ));
    assert_eq!(envelope["error"]["code"], "workspace_manifest_invalid");
    let message = envelope["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("container input `REDIS_ARGS` with an empty value"),
        "{message}"
    );
}

/// A healthcheck Compose would accept but that can never report healthy is
/// worse than none: `up --wait` then blocks on it until the wait timeout.
#[test]
fn a_healthcheck_that_could_never_report_healthy_is_refused() {
    for (declared, expected) in [
        (
            "test: [\"pg_isready\"]",
            "healthcheck test must start with CMD or CMD-SHELL",
        ),
        (
            "test: [CMD-SHELL]",
            "healthcheck test needs a non-empty command",
        ),
        (
            "test: [CMD-SHELL, \"  \"]",
            "healthcheck test needs a non-empty command",
        ),
        (
            "test: [CMD-SHELL, \"redis-cli ping\"], retries: 0",
            "healthcheck `retries` must be greater than zero",
        ),
        (
            "test: [CMD-SHELL, \"redis-cli ping\"], interval_seconds: 0",
            "healthcheck `interval_seconds` must be greater than zero",
        ),
    ] {
        let envelope = refused_redis_local(&format!(
            "{{ {COMPLETE_REDIS}, healthcheck: {{ {declared} }} }}"
        ));
        assert_eq!(envelope["error"]["code"], "workspace_manifest_invalid");
        let message = envelope["error"]["message"].as_str().expect("message");
        assert!(message.contains(expected), "{declared}: {message}");
        assert!(message.contains("`redis`"), "{declared}: {message}");
    }
}

/// Compose resolves a bare name from one process environment shared by the
/// whole project, so two local states cannot each win the same name.
#[test]
fn two_local_states_disagreeing_on_one_container_input_are_refused_before_docker() {
    let raw = manifest(
        "redis",
        &format!("{{ {COMPLETE_REDIS}, environment: {{ SHARED_INPUT: from-redis }} }}"),
    )
    .replace(
        "command: [--jetstream] }",
        "command: [--jetstream], environment: { SHARED_INPUT: from-nats } }",
    )
    .replace("consumes: [redis]", "consumes: [redis, nats]");
    let (_directory, mut command) = command(&raw);
    let output = command
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "web",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run dry-run stack plan");
    assert_eq!(output.status.code(), Some(2));
    let envelope: Value = serde_json::from_slice(&output.stderr).expect("JSON error envelope");
    assert_eq!(envelope["error"]["code"], "workspace_manifest_invalid");
    let message = envelope["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("`nats`") && message.contains("`redis`"),
        "the refusal must name both offending bindings: {message}"
    );
    assert!(
        message.contains("container input `SHARED_INPUT`"),
        "{message}"
    );
    for value in ["from-redis", "from-nats"] {
        assert!(!message.contains(value), "{message}");
    }
}
