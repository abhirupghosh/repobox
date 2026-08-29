use std::fs;

use repobox_core::ErrorKind;
use repobox_core::workspace::{
    self, BindingMode, SecretSource, StampRunnerConfig, StateEnvBinding, WorkspaceConfig,
};
use tempfile::tempdir;
use uuid::Uuid;

/// The single committed workspace fixture lives in the `repobox` crate (its
/// sole owner); every consumer references it rather than copying it.
const FIXTURE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../repobox/tests/fixtures/neura-workspace/repobox.workspace.yml"
));

/// A minimal but fully valid manifest used to exercise `validate()` in
/// isolation by mutating one field at a time.
const BASE_MANIFEST: &str = r"
version: 1
workspace: { id: 018f2c9a-0000-7000-8000-000000000000, name: demo }
members:
  - { name: backend, repo: org/repo, path: ., git: { base_branch: main } }
data: { base_environment: preprod }
bindings:
  api:
    member: backend
    role: http
    local: { exec: [run] }
    publishes: { PEPPER_API_URL: '{url}' }
state:
  postgres:
    default_mode: shared
    local: { image: img, host_port: 5432, container_port: 5432, command: [postgres] }
secrets:
  source: infisical
  paths: { backend: /a, frontend: /b, tooling: /c }
";

fn base_config() -> WorkspaceConfig {
    WorkspaceConfig::from_yaml(BASE_MANIFEST).expect("base manifest is valid")
}

#[test]
fn parses_neura_manifest_fixture() {
    let config = WorkspaceConfig::from_yaml(FIXTURE).expect("fixture manifest parses");

    assert_eq!(config.version, workspace::WORKSPACE_VERSION);
    assert_eq!(config.workspace.name, "platform");
    assert_eq!(config.members.len(), 2);
    assert_eq!(config.secrets.source, SecretSource::Infisical);

    // The corrected P0-6 values, not the design 3.4 draft.
    let frontend = config
        .members
        .iter()
        .find(|member| member.name == "frontend")
        .expect("frontend member exists");
    assert_eq!(frontend.git.base_branch, "main");

    let postgres = &config.state["postgres"];
    assert_eq!(postgres.default_mode, BindingMode::Shared);
    assert_eq!(
        postgres.preflight.join(" "),
        "python scripts/db_preflight.py --mode quick"
    );
    assert!(matches!(
        postgres.env.get("ALEMBIC_DATABASE_URL"),
        Some(StateEnvBinding::Detailed(detail)) if detail.direct && detail.refuse_when_shared
    ));
    assert!(matches!(
        postgres.env.get("DATABASE_URL"),
        Some(StateEnvBinding::Shorthand(shorthand)) if shorthand == "pooled"
    ));

    // Both `off` state services parse the quoted-YAML-1.1 sentinel correctly.
    assert_eq!(config.state["blob"].default_mode, BindingMode::Off);
    assert_eq!(config.state["nats"].default_mode, BindingMode::Off);

    assert_eq!(config.stamp_runner, None);
    assert!(
        !FIXTURE.contains("stamp_runner"),
        "committed Neura fixture must omit stamp_runner"
    );
    assert!(
        !FIXTURE.contains("stamp_runners"),
        "committed Neura fixture must omit stamp_runners"
    );

    // Round-trips through to_yaml/from_yaml with no loss, and must not emit the
    // omitted optional key (including as null) — old deny_unknown_fields
    // parsers still have to load this text.
    let yaml = config.to_yaml().expect("serializes back to YAML");
    assert!(
        !yaml.contains("stamp_runner"),
        "to_yaml must not emit stamp_runner when it is omitted: {yaml}"
    );
    let reparsed = WorkspaceConfig::from_yaml(&yaml).expect("re-parses");
    assert_eq!(config, reparsed);
    assert_eq!(reparsed.stamp_runner, None);
}

#[test]
fn rejects_unknown_workspace_field() {
    // Level 1 — an unknown key at the document root.
    let root = format!("owner: acme\n{BASE_MANIFEST}");
    assert_parse_rejected(&root);

    // Level 2 — an unknown key inside a binding.
    let binding = BASE_MANIFEST.replace(
        "    role: http\n",
        "    role: http\n    bogus_binding_field: true\n",
    );
    assert_parse_rejected(&binding);

    // Level 3 — an unknown key inside a nested local recipe.
    let nested = BASE_MANIFEST.replace(
        "    local: { exec: [run] }\n",
        "    local: { exec: [run], bogus_recipe_field: 1 }\n",
    );
    assert_parse_rejected(&nested);
}

fn assert_parse_rejected(manifest: &str) {
    let error = WorkspaceConfig::from_yaml(manifest).expect_err("unknown fields are rejected");
    assert_eq!(error.code, "workspace_parse_failed");
    assert_eq!(error.kind, ErrorKind::Usage);
}

#[test]
fn discovers_manifest_from_nested_directory() {
    let dir = tempdir().expect("tempdir");
    let manifest = dir.path().join(workspace::WORKSPACE_FILE_NAME);
    fs::write(&manifest, FIXTURE).expect("write manifest");

    let nested = dir.path().join("services").join("api");
    fs::create_dir_all(&nested).expect("create nested dirs");

    assert_eq!(workspace::discover(&nested), Some(manifest));

    let empty = tempdir().expect("empty tempdir");
    assert_eq!(workspace::discover(empty.path()), None);
}

#[test]
fn rejects_unsupported_workspace_version() {
    let mut config = base_config();
    config.version = 2;
    assert_eq!(
        config.validate().unwrap_err().code,
        "unsupported_workspace_version"
    );
}

#[test]
fn rejects_nil_workspace_id() {
    let mut config = base_config();
    config.workspace.id = Uuid::nil();
    assert_eq!(config.validate().unwrap_err().code, "invalid_workspace_id");
}

#[test]
fn rejects_empty_workspace_name() {
    let mut config = base_config();
    config.workspace.name = "   ".to_owned();
    assert_eq!(
        config.validate().unwrap_err().code,
        "invalid_workspace_name"
    );
}

#[test]
fn rejects_unknown_workspace_member() {
    let mut config = base_config();
    config.bindings.get_mut("api").unwrap().member = "ghost".to_owned();
    assert_eq!(
        config.validate().unwrap_err().code,
        "unknown_workspace_member"
    );
}

#[test]
fn rejects_unknown_binding_reference() {
    let mut config = base_config();
    config.bindings.get_mut("api").unwrap().consumes = vec!["ghost".to_owned()];
    assert_eq!(
        config.validate().unwrap_err().code,
        "unknown_binding_reference"
    );
}

#[test]
fn allows_state_binding_reference_in_consumes() {
    let manifest = BASE_MANIFEST.replace(
        "    local: { exec: [run] }\n",
        "    local: { exec: [run] }\n    consumes: [postgres]\n",
    );

    let config = WorkspaceConfig::from_yaml(&manifest)
        .expect("a code binding may consume a declared state binding");
    assert_eq!(config.bindings["api"].consumes, ["postgres"]);
}

#[test]
fn rejects_duplicate_workspace_env() {
    let mut config = base_config();
    let clone = config.bindings["api"].clone();
    config.bindings.insert("api_mirror".to_owned(), clone);
    assert_eq!(
        config.validate().unwrap_err().code,
        "duplicate_workspace_env"
    );
}

#[test]
fn rejects_illegal_binding_mode() {
    let mut config = base_config();
    config.state.get_mut("postgres").unwrap().default_mode = BindingMode::Hosted;
    assert_eq!(config.validate().unwrap_err().code, "illegal_binding_mode");
}

#[test]
fn rejects_missing_local_recipe() {
    let mut config = base_config();
    config.bindings.get_mut("api").unwrap().local = None;
    assert!(config.validate().is_ok());
}

/// The nested untagged enum must still honor `deny_unknown_fields`: a bogus key
/// inside a `{ direct, refuse_when_shared }` detail map matches neither variant
/// and is rejected at parse time (untagged enums are the classic silent-accept
/// hazard — prove it does not happen here).
#[test]
fn rejects_bogus_key_in_state_env_binding() {
    let manifest = BASE_MANIFEST.replace(
        "    local: { image: img, host_port: 5432, container_port: 5432, command: [postgres] }\n",
        "    local: { image: img, host_port: 5432, container_port: 5432, command: [postgres] }\n    env:\n      DATABASE_URL: { direct: true, bogus_detail: 1 }\n",
    );
    assert_parse_rejected(&manifest);
}

#[test]
fn rejects_duplicate_workspace_member() {
    let manifest = BASE_MANIFEST.replace(
        "  - { name: backend, repo: org/repo, path: ., git: { base_branch: main } }\n",
        "  - { name: backend, repo: org/repo, path: ., git: { base_branch: main } }\n  - { name: backend, repo: org/other, path: ./other }\n",
    );
    let error = WorkspaceConfig::from_yaml(&manifest).expect_err("duplicate member rejected");
    assert_eq!(error.code, "duplicate_workspace_member");
    assert_eq!(error.kind, ErrorKind::Usage);
}

#[test]
fn rejects_binding_name_shared_by_code_and_state() {
    let mut config = base_config();
    let state = config.state["postgres"].clone();
    config.state.insert("api".to_owned(), state);

    let error = config
        .validate()
        .expect_err("code and state bindings share one namespace");
    assert_eq!(error.code, "duplicate_workspace_binding");
    assert_eq!(error.kind, ErrorKind::Usage);
    assert_eq!(
        error.suggestion.as_deref(),
        Some("Rename one entry so every binding name is unique across bindings and state.")
    );
}

#[test]
fn rejects_invalid_binding_env_name() {
    let manifest = BASE_MANIFEST.replace(
        "    publishes: { PEPPER_API_URL: '{url}' }\n",
        "    publishes: { PEPPER_API_URL: '{url}' }\n    env:\n      \"1BAD\": { value: x }\n",
    );
    let error = WorkspaceConfig::from_yaml(&manifest).expect_err("invalid env name rejected");
    assert_eq!(error.code, "invalid_environment_variable");
}

#[test]
fn rejects_conflicting_env_value() {
    let manifest = BASE_MANIFEST.replace(
        "    publishes: { PEPPER_API_URL: '{url}' }\n",
        "    publishes: { PEPPER_API_URL: '{url}' }\n    env:\n      BOTH: { value: x, generated: { bytes: 16 } }\n",
    );
    let error =
        WorkspaceConfig::from_yaml(&manifest).expect_err("conflicting value source rejected");
    assert_eq!(error.code, "conflicting_env_value");
}

#[test]
fn rejects_invalid_state_env_name() {
    let manifest = BASE_MANIFEST.replace(
        "    local: { image: img, host_port: 5432, container_port: 5432, command: [postgres] }\n",
        "    local: { image: img, host_port: 5432, container_port: 5432, command: [postgres] }\n    env: { \"2BAD\": url }\n",
    );
    let error = WorkspaceConfig::from_yaml(&manifest).expect_err("invalid state env name rejected");
    assert_eq!(error.code, "invalid_environment_variable");
}

fn with_stamp_runner(member: &str, package: &str) -> String {
    format!("{BASE_MANIFEST}\nstamp_runner:\n  member: {member:?}\n  package: {package:?}\n")
}

#[test]
fn stamp_runner_is_optional_and_round_trips_when_present() {
    let config = WorkspaceConfig::from_yaml(&with_stamp_runner("backend", "demo-api"))
        .expect("explicit stamp_runner parses");
    let runner = config
        .stamp_runner
        .as_ref()
        .expect("stamp_runner is present");
    assert_eq!(runner.member, "backend");
    assert_eq!(runner.package, "demo-api");

    let yaml = config.to_yaml().expect("serializes");
    assert!(yaml.contains("stamp_runner:"));
    assert!(yaml.contains("member: backend"));
    assert!(yaml.contains("package: demo-api"));
    let reparsed = WorkspaceConfig::from_yaml(&yaml).expect("re-parses");
    assert_eq!(config, reparsed);
}

#[test]
fn omitted_stamp_runner_on_a_workspace_without_backend_still_parses() {
    let manifest = BASE_MANIFEST
        .replace("name: backend", "name: app")
        .replace("member: backend", "member: app");
    let config = WorkspaceConfig::from_yaml(&manifest)
        .expect("omitted stamp_runner is not a parse-time default");
    assert_eq!(config.stamp_runner, None);
    assert_eq!(config.members[0].name, "app");
    let yaml = config.to_yaml().expect("serializes");
    assert!(!yaml.contains("stamp_runner"));
}

#[test]
fn unknown_stamp_runners_key_and_unknown_inner_fields_fail_parse() {
    assert_parse_rejected(&format!(
        "{BASE_MANIFEST}\nstamp_runners:\n  member: backend\n  package: demo-api\n"
    ));
    assert_parse_rejected(&format!(
        "{BASE_MANIFEST}\nstamp_runner:\n  member: backend\n  package: demo-api\n  uv_package: demo-api\n"
    ));
    assert_parse_rejected(&format!(
        "{BASE_MANIFEST}\nstamp_runner:\n  member: backend\n  package: demo-api\n  interpreter: python\n"
    ));
    assert_parse_rejected(&format!(
        "{BASE_MANIFEST}\nstamp_runner:\n  member: backend\n  package: demo-api\n  argv: [python]\n"
    ));
}

#[test]
fn stamp_runner_requires_both_member_and_package() {
    assert_parse_rejected(&format!(
        "{BASE_MANIFEST}\nstamp_runner:\n  member: backend\n"
    ));
    assert_parse_rejected(&format!(
        "{BASE_MANIFEST}\nstamp_runner:\n  package: demo-api\n"
    ));
}

#[test]
fn stamp_runner_rejects_empty_or_unsafe_fields() {
    for (member, package) in [
        ("", "demo-api"),
        ("   ", "demo-api"),
        ("backend", ""),
        ("backend", "   "),
        ("backend", "demo/api"),
        ("backend", "demo\\api"),
        ("backend", "demo api"),
        ("backend", "-demo-api"),
        ("backend", "."),
        ("backend", ".."),
    ] {
        let error = WorkspaceConfig::from_yaml(&with_stamp_runner(member, package))
            .expect_err("unsafe stamp_runner is refused");
        assert_eq!(error.code, "invalid_stamp_runner", "{member:?} {package:?}");
        assert_eq!(error.kind, ErrorKind::Usage);
    }
}

#[test]
fn stamp_runner_unknown_member_uses_existing_reference_code() {
    let error = WorkspaceConfig::from_yaml(&with_stamp_runner("ghost", "demo-api"))
        .expect_err("unknown member is refused");
    assert_eq!(error.code, "unknown_member_reference");
    assert_eq!(error.kind, ErrorKind::Usage);
}

#[test]
fn stamp_runner_config_parses_as_its_own_type() {
    let runner: StampRunnerConfig =
        serde_yaml_ng::from_str("member: backend\npackage: demo-api\n").expect("fragment parses");
    assert_eq!(runner.member, "backend");
    assert_eq!(runner.package, "demo-api");
    assert!(
        serde_yaml_ng::from_str::<StampRunnerConfig>(
            "member: backend\npackage: demo-api\nargv: [python]\n"
        )
        .is_err()
    );
}
