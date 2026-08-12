#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use repobox_core::stack::GuardCode;
use repobox_core::workspace::WorkspaceConfig;
use serde_json::Value;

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
        .env_remove("REPOBOX_ENV")
        .env_remove("PLANETSCALE_SERVICE_TOKEN_ID")
        .env_remove("PLANETSCALE_SERVICE_TOKEN");
    command
}

fn fixture_repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/neura-workspace")
}

fn agent_context(repository: &Path) -> Value {
    let output = isolated_command(repository)
        .args(["agent-context", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "agent-context failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn contains_url_credentials(value: &Value) -> bool {
    match value {
        Value::String(value) => {
            value.split_once("://").is_some_and(|(_, remainder)| {
                let authority = remainder.split('/').next().unwrap_or(remainder);
                authority.contains(':') && authority.contains('@')
            }) || value
                .split_once('@')
                .is_some_and(|(userinfo, _)| userinfo.contains(':'))
        }
        Value::Array(values) => values.iter().any(contains_url_credentials),
        Value::Object(values) => values.values().any(contains_url_credentials),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

#[test]
fn workspace_is_null_without_a_manifest() {
    let repository = tempfile::tempdir().unwrap();
    let context = agent_context(repository.path());
    assert_eq!(context["schema_version"], 1);
    assert!(context["data"]["workspace"].is_null());
}

#[test]
fn workspace_block_lists_bindings_and_legal_modes() {
    let repository = fixture_repository();
    let context = agent_context(&repository);
    let workspace = &context["data"]["workspace"];
    let binding_names = workspace["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|binding| binding["name"].as_str())
        .collect::<Vec<_>>();

    for name in ["web", "api", "worker"] {
        assert!(binding_names.contains(&name), "missing binding {name}");
    }
    assert!(
        workspace["legal_local"]
            .as_array()
            .unwrap()
            .contains(&Value::from("api"))
    );
    assert!(
        workspace["legal_local"]
            .as_array()
            .unwrap()
            .contains(&Value::from("web"))
    );
    assert!(
        workspace["legal_branch"]
            .as_array()
            .unwrap()
            .contains(&Value::from("postgres"))
    );
    assert!(
        !workspace["legal_branch"]
            .as_array()
            .unwrap()
            .contains(&Value::from("web"))
    );
    assert_eq!(
        workspace["mode_precedence"],
        serde_json::json!(["flag", "env", "guard", "manifest"])
    );

    let branch = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(&repository)
        .output()
        .unwrap();
    assert!(branch.status.success());
    let branch = String::from_utf8(branch.stdout).unwrap().trim().to_owned();
    let expected_environment = if branch.is_empty() {
        let commit = std::process::Command::new("git")
            .args(["rev-parse", "--short=12", "HEAD"])
            .current_dir(&repository)
            .output()
            .unwrap();
        assert!(commit.status.success());
        format!(
            "detached-{}",
            String::from_utf8(commit.stdout).unwrap().trim()
        )
    } else {
        branch
    };
    assert_eq!(workspace["environment"], expected_environment);
}

#[test]
fn new_environment_variables_are_advertised() {
    let context = agent_context(&fixture_repository());
    let variables = context["data"]["environment_variables"].as_array().unwrap();
    for name in ["REPOBOX_LOCAL", "REPOBOX_BRANCH"] {
        assert!(
            variables.iter().any(|variable| variable["name"] == name),
            "missing environment variable {name}"
        );
    }
}

#[test]
fn workspace_block_contains_no_values() {
    let repository = fixture_repository();
    let context = agent_context(&repository);
    let workspace = &context["data"]["workspace"];
    let manifest = WorkspaceConfig::load(&repository.join("repobox.workspace.yml")).unwrap();

    for value in manifest
        .bindings
        .values()
        .flat_map(|binding| binding.env.values())
        .filter_map(|entry| entry.value.as_deref())
    {
        assert!(
            !workspace.to_string().contains(value),
            "workspace output exposed manifest environment value {value:?}"
        );
    }
    assert!(!contains_url_credentials(workspace));

    let raw_manifest = fs::read_to_string(repository.join("repobox.workspace.yml")).unwrap();
    for (locator, expected) in [
        (
            "https://user:password@example.invalid/platform",
            "https://example.invalid/platform",
        ),
        (
            "user:password@example.invalid:platform",
            "example.invalid:platform",
        ),
        (
            "git@example.invalid:platform",
            "git@example.invalid:platform",
        ),
        (
            "https://example.invalid/platform?access_token=secret-token",
            "https://example.invalid/platform",
        ),
        (
            "https://example.invalid/platform#access_token=secret-token",
            "https://example.invalid/platform",
        ),
    ] {
        let credential_repository = tempfile::tempdir().unwrap();
        fs::write(
            credential_repository.path().join("repobox.workspace.yml"),
            raw_manifest.replace("abhirupghosh/platform,", &format!("{locator},")),
        )
        .unwrap();
        let credential_context = agent_context(credential_repository.path());
        let credential_workspace = &credential_context["data"]["workspace"];
        assert!(!contains_url_credentials(credential_workspace));
        assert!(
            credential_workspace["members"]
                .as_array()
                .unwrap()
                .iter()
                .any(|member| member["repo"] == expected)
        );
        assert!(!credential_workspace.to_string().contains("secret-token"));
    }
}

#[test]
fn guard_codes_match_the_core_catalog() {
    let context = agent_context(&fixture_repository());
    for guard in context["data"]["workspace"]["guards"].as_array().unwrap() {
        serde_json::from_value::<GuardCode>(guard["code"].clone())
            .expect("agent-context advertised an unknown guard code");
    }
}
