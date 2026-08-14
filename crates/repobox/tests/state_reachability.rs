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
