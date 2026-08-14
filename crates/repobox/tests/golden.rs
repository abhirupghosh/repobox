#![cfg(unix)]

//! Golden-test harness for the stack agent contract.
//!
//! Set `REPOBOX_UPDATE_GOLDEN=1` to replace an expected file after reviewing
//! the normalized output. Lifecycle-specific fixtures and committed goldens
//! are generated from the current P1B-9 lifecycle contract.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use repobox_core::config::RepoboxConfig;
use repobox_core::paths::RepoboxPaths;
use serde_json::{Map, Value};
use uuid::Uuid;

const NETWORK_EXECUTABLES: &[&str] = &[
    "curl",
    "docker",
    "infisical",
    "pscale",
    "railway",
    "uv",
    "xata",
];
const GOLDEN_ENVIRONMENT: &str = "golden-test";
const WORKSPACE_ID: &str = "0a6d2cb9-23ea-4b7f-a74f-70855a32e680";

#[derive(Debug, Eq, PartialEq)]
enum SnapshotEntry {
    Directory(PathBuf),
    File(PathBuf, Vec<u8>),
    Symlink(PathBuf, OsString),
}

fn command(repository: &Path) -> Command {
    let mut command = Command::cargo_bin("repobox").expect("repobox test binary");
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
    command
        .env("HOME", repository.join(".test-home"))
        .env("XDG_CONFIG_HOME", repository.join(".test-xdg/config"))
        .env("XDG_STATE_HOME", repository.join(".test-xdg/state"))
        .env("XDG_CACHE_HOME", repository.join(".test-xdg/cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env_remove("REPOBOX_ENV")
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH")
        .env_remove("PLANETSCALE_SERVICE_TOKEN_ID")
        .env_remove("PLANETSCALE_SERVICE_TOKEN")
        .env_remove("REPOBOX_XATA_API_KEY")
        .env_remove("XATA_API_KEY");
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

fn fixture_workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/neura-workspace")
}

fn copy_fixture_workspace(target: &Path) {
    fs::create_dir_all(target).expect("create temporary workspace");
    fs::copy(
        fixture_workspace().join("repobox.workspace.yml"),
        target.join("repobox.workspace.yml"),
    )
    .expect("copy canonical workspace fixture");
}

fn normalize(value: Value, repository: &Path) -> Value {
    fn visit(value: Value, repository: &str, key: Option<&str>) -> Value {
        if matches!(
            key,
            Some("timestamp" | "version" | "manifest_path" | "config_path" | "repository")
        ) {
            return Value::String(
                match key.expect("matched key") {
                    "timestamp" => "<timestamp>",
                    "version" => "<version>",
                    "manifest_path" => "<manifest_path>",
                    "config_path" => "<config_path>",
                    "repository" => "<repository>",
                    _ => unreachable!(),
                }
                .to_owned(),
            );
        }
        match value {
            Value::Array(values) => Value::Array(
                values
                    .into_iter()
                    .map(|value| visit(value, repository, None))
                    .collect(),
            ),
            Value::Object(values) => {
                let mut entries = values.into_iter().collect::<Vec<_>>();
                entries.sort_by(|left, right| left.0.cmp(&right.0));
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, value)| {
                            let value = visit(value, repository, Some(&key));
                            (key, value)
                        })
                        .collect::<Map<_, _>>(),
                )
            }
            Value::String(mut value) => {
                if key.is_some_and(|key| key.ends_with("_KEY_PREFIX")) {
                    return Value::String("<namespace>".to_owned());
                }
                if Uuid::parse_str(&value).is_ok() {
                    return Value::String("<uuid>".to_owned());
                }
                for state_root in [
                    format!("{repository}/.test-xdg/state/repobox"),
                    format!(
                        "{repository}/.test-home/Library/Application Support/dev.abhirupghosh.repobox"
                    ),
                ] {
                    if !repository.is_empty() && value.contains(&state_root) {
                        value = value.replace(&state_root, "<state>");
                    }
                }
                if !repository.is_empty() && value.contains(repository) {
                    value = value.replace(repository, "<repo>");
                }
                Value::String(value)
            }
            other => other,
        }
    }

    visit(value, &repository.to_string_lossy(), None)
}

fn first_jsonl_object(stdout: &[u8]) -> Value {
    let line = stdout
        .split(|byte| *byte == b'\n')
        .find(|line| !line.iter().all(u8::is_ascii_whitespace))
        .expect("JSONL output contains an object");
    serde_json::from_slice(line).expect("first JSONL line is valid JSON")
}

fn assert_golden_at(directory: &Path, name: &str, value: Value, update: bool) {
    let path = directory.join(format!("{name}.json"));
    let encoded = format!(
        "{}\n",
        serde_json::to_string_pretty(&value).expect("encode normalized golden")
    );
    if update {
        fs::create_dir_all(directory).expect("create golden directory");
        fs::write(path, encoded).expect("update golden file");
    } else {
        assert_eq!(
            fs::read_to_string(&path).expect("read committed golden"),
            encoded,
            "golden mismatch for {name}; inspect the contract change before setting REPOBOX_UPDATE_GOLDEN=1"
        );
    }
}

fn assert_golden(name: &str, value: Value) {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    assert_golden_at(
        &directory,
        name,
        value,
        std::env::var("REPOBOX_UPDATE_GOLDEN").as_deref() == Ok("1"),
    );
}

fn install_fail_fast_network_shims(repository: &Path) -> PathBuf {
    let binary_directory = repository.join("bin");
    let marker = repository.join("network-executable-invoked");
    fs::create_dir_all(&binary_directory).expect("create shim directory");
    for executable in NETWORK_EXECUTABLES {
        let path = binary_directory.join(executable);
        fs::write(
            &path,
            "#!/bin/sh\n: > \"$REPOBOX_TEST_NETWORK_MARKER\"\nexit 97\n",
        )
        .expect("write fail-fast shim");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("make fail-fast shim executable");
    }
    marker
}

fn repository_snapshot(repository: &Path) -> Vec<SnapshotEntry> {
    fn visit(root: &Path, directory: &Path, entries: &mut Vec<SnapshotEntry>) {
        let mut children = fs::read_dir(directory)
            .expect("read snapshot directory")
            .map(|entry| entry.expect("read snapshot entry").path())
            .collect::<Vec<_>>();
        children.sort();
        for path in children {
            let relative = path
                .strip_prefix(root)
                .expect("snapshot path remains under repository")
                .to_path_buf();
            let metadata = fs::symlink_metadata(&path).expect("read snapshot metadata");
            if metadata.file_type().is_symlink() {
                entries.push(SnapshotEntry::Symlink(
                    relative,
                    fs::read_link(&path)
                        .expect("read snapshot symlink")
                        .into_os_string(),
                ));
            } else if metadata.is_dir() {
                entries.push(SnapshotEntry::Directory(relative));
                visit(root, &path, entries);
            } else if metadata.is_file() {
                entries.push(SnapshotEntry::File(
                    relative,
                    fs::read(&path).expect("read snapshot file"),
                ));
            } else {
                panic!("unsupported snapshot entry type at {}", path.display());
            }
        }
    }

    let mut entries = Vec::new();
    visit(repository, repository, &mut entries);
    entries
}

fn seed_empty_legacy_config(repository: &Path) -> Vec<u8> {
    let contents = br#"version: 1
project:
  id: 6baa4e7c-0110-4990-a328-d08f4f393f23
  name: golden-fixture
runtime:
  driver: native
  native:
    command: ["true"]
services: {}
"#
    .to_vec();
    fs::write(repository.join(".repobox.yml"), &contents).expect("seed legacy config");
    contents
}

fn assert_legacy_config_unchanged(repository: &Path, before: &[u8], workspace_bindings: &[&str]) {
    let path = repository.join(".repobox.yml");
    assert_eq!(fs::read(&path).expect("read legacy config"), before);
    let config = RepoboxConfig::load(&path).expect("parse legacy config");
    for binding in workspace_bindings {
        assert!(
            !config.services.contains_key(*binding),
            "workspace binding {binding} entered legacy config.services"
        );
    }
}

fn assert_error_envelope(value: &Value, expected_code: &str) {
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["error"]["code"], expected_code);
    for field in ["kind", "message", "suggestion"] {
        assert!(
            value["error"][field]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "error envelope has empty {field}"
        );
    }
}

fn plan_output(repository: &Path, modes: &[&str]) -> std::process::Output {
    let mut arguments = vec!["stack", "up", "--environment", GOLDEN_ENVIRONMENT];
    arguments.extend_from_slice(modes);
    arguments.extend_from_slice(&["--dry-run", "--json", "--no-input"]);
    isolated_command(repository)
        .args(arguments)
        .output()
        .expect("run stack plan")
}

fn normalized_plan(repository: &Path, modes: &[&str]) -> Value {
    let output = plan_output(repository, modes);
    assert!(
        output.status.success(),
        "stack plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    normalize(first_jsonl_object(&output.stdout), repository)
}

fn golden_repository() -> tempfile::TempDir {
    let repository = tempfile::tempdir().expect("create golden repository");
    copy_fixture_workspace(repository.path());
    repository
}

fn seed_url_state(repository: &Path) {
    let workspace_id = Uuid::parse_str(WORKSPACE_ID).expect("workspace UUID");
    let path = isolated_paths(repository)
        .workspace_state(workspace_id, GOLDEN_ENVIRONMENT)
        .join("stack/state.json");
    fs::create_dir_all(path.parent().expect("state parent")).expect("create state directory");
    let state = serde_json::json!({
        "state_version": 2,
        "invocation_id": "7bd560e7-68bb-4ad1-af1a-2922483ddb01",
        "launch_complete": true,
        "status": {
            "workspace": "platform",
            "environment": GOLDEN_ENVIRONMENT,
            "bindings": [{
                "name": "web",
                "member": "frontend",
                "kind": "code",
                "mode": "local",
                "mode_source": "flag",
                "url": "https://sandbox.example.test/",
                "health": null,
                "namespace": null,
                "guard": null,
                "publishes": {"NEURA_APP_BASE_URL": "https://sandbox.example.test/"},
                "health_state": "not_applicable",
                "pid": null,
                "detail": null
            }],
            "isolation": {"namespace": "rbx-golden-test", "namespace_env": {}}
        },
        "processes": [],
        "recorded_at_unix_ms": 0
    });
    fs::write(
        path,
        serde_json::to_vec_pretty(&state).expect("encode state fixture"),
    )
    .expect("write state fixture");
}

fn initialize_environment_branch(repository: &Path) {
    let init = std::process::Command::new("git")
        .args(["init", "-q", "-b", GOLDEN_ENVIRONMENT])
        .current_dir(repository)
        .status()
        .expect("initialize test git repository");
    assert!(init.success(), "could not initialize environment branch");
}

#[test]
fn harness_normalizes_dynamic_fields_and_sorts_objects() {
    let repository = Path::new("/tmp/golden-repository");
    let normalized = normalize(
        serde_json::json!({
            "z": {"repository": "/tmp/golden-repository", "timestamp": "now"},
            "id": "6baa4e7c-0110-4990-a328-d08f4f393f23",
            "path": "/tmp/golden-repository/member/file",
            "version": "0.1.0",
            "a": 1
        }),
        repository,
    );
    assert_eq!(
        serde_json::to_string(&normalized).unwrap(),
        r#"{"a":1,"id":"<uuid>","path":"<repo>/member/file","version":"<version>","z":{"repository":"<repository>","timestamp":"<timestamp>"}}"#
    );
}

#[test]
fn harness_normalizes_linux_and_macos_state_roots() {
    let repository = Path::new("/tmp/golden-repository");
    for path in [
        "/tmp/golden-repository/.test-xdg/state/repobox/workspaces/id/env/stack/state.json",
        "/tmp/golden-repository/.test-home/Library/Application Support/dev.abhirupghosh.repobox/workspaces/id/env/stack/state.json",
    ] {
        let normalized = normalize(Value::String(format!("missing at {path}")), repository);
        assert_eq!(
            normalized,
            Value::String("missing at <state>/workspaces/id/env/stack/state.json".to_owned())
        );
    }
}

#[test]
fn harness_normalizes_key_prefix_namespaces_away_from_secret_scanner_shapes() {
    let normalized = normalize(
        serde_json::json!({
            "REDIS_KEY_PREFIX": "rbx-fixture",
            "S3_KEY_PREFIX": null,
            "NEURA_TEMPORAL_NAMESPACE": "rbx-fixture"
        }),
        Path::new("/tmp/repository"),
    );
    assert_eq!(normalized["REDIS_KEY_PREFIX"], "<namespace>");
    assert!(normalized["S3_KEY_PREFIX"].is_null());
    assert_eq!(normalized["NEURA_TEMPORAL_NAMESPACE"], "rbx-fixture");
}

#[test]
fn harness_parses_only_the_first_jsonl_object() {
    assert_eq!(
        first_jsonl_object(b"\n{\"event\":\"plan\"}\n{\"event\":\"result\"}\n"),
        serde_json::json!({"event": "plan"})
    );
}

#[test]
fn harness_updates_then_compares_a_golden() {
    let directory = tempfile::tempdir().unwrap();
    let value = serde_json::json!({"a": 1, "b": null});
    assert_golden_at(directory.path(), "harness", value.clone(), true);
    assert_golden_at(directory.path(), "harness", value, false);
}

#[test]
fn harness_network_shims_fail_fast_and_record_invocation() {
    let repository = tempfile::tempdir().unwrap();
    let marker = install_fail_fast_network_shims(repository.path());
    let status = std::process::Command::new(repository.path().join("bin/curl"))
        .env("REPOBOX_TEST_NETWORK_MARKER", &marker)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(97));
    assert!(marker.exists());
}

#[test]
fn harness_repository_snapshot_tracks_directories_files_and_symlinks() {
    let repository = tempfile::tempdir().unwrap();
    fs::create_dir(repository.path().join("empty")).unwrap();
    fs::write(repository.path().join("file"), b"before").unwrap();
    std::os::unix::fs::symlink("file", repository.path().join("link")).unwrap();
    let before = repository_snapshot(repository.path());
    fs::write(repository.path().join("file"), b"after").unwrap();
    assert_ne!(repository_snapshot(repository.path()), before);
    fs::write(repository.path().join("file"), b"before").unwrap();
    assert_eq!(repository_snapshot(repository.path()), before);
}

#[test]
fn harness_legacy_config_invariant_uses_the_typed_surface() {
    let repository = tempfile::tempdir().unwrap();
    let before = seed_empty_legacy_config(repository.path());
    assert_legacy_config_unchanged(repository.path(), &before, &["api", "web", "worker"]);
}

#[test]
fn harness_error_envelope_requires_actionable_fields() {
    assert_error_envelope(
        &serde_json::json!({
            "schema_version": 1,
            "error": {
                "kind": "usage",
                "code": "illegal_mode_for_kind",
                "message": "mode is illegal",
                "suggestion": "Choose a legal mode."
            }
        }),
        "illegal_mode_for_kind",
    );
}

#[test]
fn harness_copies_the_canonical_fixture_and_builds_isolated_commands() {
    let repository = tempfile::tempdir().unwrap();
    copy_fixture_workspace(repository.path());
    assert!(repository.path().join("repobox.workspace.yml").exists());
    let _command = isolated_command(repository.path());
    std::hint::black_box(assert_golden as fn(&str, Value));
}

#[test]
fn golden_stack_plan_frontend_only() {
    let repository = golden_repository();
    assert_golden(
        "stack_plan_frontend_only",
        normalized_plan(repository.path(), &["--local", "web"]),
    );
}

#[test]
fn golden_stack_plan_branched_backend() {
    let repository = golden_repository();
    let manifest_path = repository.path().join("repobox.workspace.yml");
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents
        .replacen(
            "      health: /health\n    publishes:\n",
            "      health: /health\n    consumes: [postgres]\n    publishes:\n",
            1,
        )
        .replacen(
            "    role: queue_consumer                      # drives the temporal guard\n    local:",
            "    role: queue_consumer                      # drives the temporal guard\n    consumes: [temporal]\n    local:",
            1,
        );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
    let plan = normalized_plan(
        repository.path(),
        &[
            "--local", "api", "--local", "worker", "--branch", "postgres",
        ],
    );
    let temporal = plan["data"]["bindings"]
        .as_array()
        .expect("plan bindings")
        .iter()
        .find(|binding| binding["name"] == "temporal")
        .expect("temporal binding");
    assert_eq!(temporal["mode"], "local");
    assert_eq!(temporal["mode_source"], "guard");
    assert_eq!(temporal["guard"]["code"], "shared_temporal_refused");
    assert_eq!(
        plan["data"]["provider_calls"],
        serde_json::json!([
            {"provider":"xata","action":"create_branch","resource":"postgres"},
            {"provider":"repobox","action":"stamp_identity","resource":"postgres"},
            {"provider":"repobox","action":"ensure_runtime_role","resource":"postgres"},
            {"provider":"repobox","action":"run_preflight","resource":"postgres"},
            {"provider":"repobox","action":"handoff_credentials","resource":"postgres"}
        ])
    );
    assert_golden("stack_plan_branched_backend", plan);
}

#[test]
fn golden_stack_plan_full_stack() {
    let repository = golden_repository();
    let plan = normalized_plan(repository.path(), &["--local", "web", "--local", "api"]);
    let bindings = plan["data"]["bindings"].as_array().expect("plan bindings");
    for (name, url) in [
        ("web", "http://127.0.0.1:3517"),
        ("api", "http://127.0.0.1:8000"),
    ] {
        let binding = bindings
            .iter()
            .find(|binding| binding["name"] == name)
            .unwrap_or_else(|| panic!("full-stack plan omitted {name}"));
        assert_eq!(binding["mode"], "local");
        assert_eq!(binding["mode_source"], "flag");
        assert_eq!(binding["url"], url);
    }
    assert!(
        plan["data"]["warnings"]
            .as_array()
            .expect("plan warnings")
            .iter()
            .all(|warning| warning["code"] != "shared_frontend_is_shared"),
        "local frontend incorrectly emitted the shared-frontend warning"
    );
    assert_golden("stack_plan_full_stack", plan);
}

#[test]
fn golden_stack_status_not_running() {
    let repository = golden_repository();
    let output = isolated_command(repository.path())
        .args([
            "stack",
            "status",
            "--environment",
            GOLDEN_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run stack status");
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    let value: Value = serde_json::from_slice(&output.stderr).expect("status error envelope");
    assert_error_envelope(&value, "stack_not_running");
    assert_golden(
        "stack_status_not_running",
        normalize(value, repository.path()),
    );
}

#[test]
fn golden_stack_url() {
    let repository = golden_repository();
    initialize_environment_branch(repository.path());
    seed_url_state(repository.path());
    let output = isolated_command(repository.path())
        .args(["stack", "url", "--json", "--no-input"])
        .output()
        .expect("run stack url");
    assert!(
        output.status.success(),
        "stack url failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("url success envelope");
    assert_eq!(
        value["data"]["urls"]["web"],
        "https://sandbox.example.test/"
    );
    assert_golden("stack_url", normalize(value, repository.path()));
}

#[test]
fn golden_agent_context_workspace() {
    let repository = golden_repository();
    let output = isolated_command(repository.path())
        .env("REPOBOX_ENV", GOLDEN_ENVIRONMENT)
        .args(["agent-context", "--json", "--no-input"])
        .output()
        .expect("run agent-context");
    assert!(
        output.status.success(),
        "agent-context failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("agent context envelope");
    assert_golden(
        "agent_context_workspace",
        normalize(value["data"]["workspace"].clone(), repository.path()),
    );
}

#[test]
fn golden_error_migration_refused() {
    let repository = golden_repository();
    let manifest_path = repository.path().join("repobox.workspace.yml");
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents.replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    consumes: [postgres]\n    publishes:\n",
        1,
    );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
    let output = isolated_command(repository.path())
        .env("REPOBOX_LOCAL", "api")
        .args([
            "stack",
            "exec",
            "--environment",
            GOLDEN_ENVIRONMENT,
            "--json",
            "--no-input",
            "--",
            "alembic",
            "upgrade",
            "head",
        ])
        .output()
        .expect("run refused migration");
    assert_eq!(output.status.code(), Some(5));
    assert!(output.stdout.is_empty());
    let value: Value = serde_json::from_slice(&output.stderr).expect("migration error envelope");
    assert_error_envelope(&value, "migration_against_shared_data_refused");
    assert_golden(
        "error_migration_refused",
        normalize(value, repository.path()),
    );
}

#[test]
fn golden_error_illegal_mode() {
    let repository = golden_repository();
    let output = isolated_command(repository.path())
        .args([
            "stack",
            "up",
            "--environment",
            GOLDEN_ENVIRONMENT,
            "--branch",
            "api",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run illegal mode");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let value: Value = serde_json::from_slice(&output.stderr).expect("illegal-mode error envelope");
    assert_error_envelope(&value, "illegal_mode_for_kind");
    assert_golden("error_illegal_mode", normalize(value, repository.path()));
}

#[test]
fn goldens_are_deterministic() {
    let repository = golden_repository();
    let first = normalized_plan(repository.path(), &["--local", "web"]);
    let second = normalized_plan(repository.path(), &["--local", "web"]);
    assert_eq!(
        serde_json::to_vec(&first).expect("encode first plan"),
        serde_json::to_vec(&second).expect("encode second plan")
    );
}

#[test]
fn stack_up_dry_run_makes_zero_provider_calls() {
    let repository = golden_repository();
    let manifest_path = repository.path().join("repobox.workspace.yml");
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents.replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    consumes: [postgres]\n    publishes:\n",
        1,
    );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
    let marker = install_fail_fast_network_shims(repository.path());
    let before = repository_snapshot(repository.path());
    let output = isolated_command(repository.path())
        .env("REPOBOX_TEST_NETWORK_MARKER", &marker)
        .args([
            "stack",
            "up",
            "--environment",
            GOLDEN_ENVIRONMENT,
            "--local",
            "api",
            "--branch",
            "postgres",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run hermetic stack plan");
    assert!(
        output.status.success(),
        "stack plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!marker.exists(), "provider or network shim was invoked");
    let plan = first_jsonl_object(&output.stdout);
    assert_eq!(
        plan["data"]["provider_calls"],
        serde_json::json!([
            {"provider":"xata","action":"create_branch","resource":"postgres"},
            {"provider":"repobox","action":"stamp_identity","resource":"postgres"},
            {"provider":"repobox","action":"ensure_runtime_role","resource":"postgres"},
            {"provider":"repobox","action":"run_preflight","resource":"postgres"},
            {"provider":"repobox","action":"handoff_credentials","resource":"postgres"}
        ])
    );
    assert_eq!(
        repository_snapshot(repository.path()),
        before,
        "dry-run changed the repository or an isolated HOME/XDG root"
    );
}

#[test]
fn workspace_bindings_never_enter_legacy_config_services() {
    let repository = golden_repository();
    let before = seed_empty_legacy_config(repository.path());
    let output = plan_output(repository.path(), &["--local", "api"]);
    assert!(
        output.status.success(),
        "stack plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_legacy_config_unchanged(repository.path(), &before, &["api", "web", "worker"]);
}
