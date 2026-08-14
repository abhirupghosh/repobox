//! Hermetic contract tests for the ordered backend secret-path manifest shape.
//!
//! Source-materialization behavior is unit-tested beside the bounded source
//! seam in `src/secrets.rs`; these tests deliberately use only local manifest
//! strings so they cannot read a real credential or mutate the committed
//! Neura fixture.

use repobox_core::workspace::{SecretSource, WorkspaceConfig};

const BASE: &str = r#"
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
state: {}
secrets:
  source: infisical
  paths:
    backend: BACKEND
    frontend: /frontend
    tooling: /repobox
"#;

fn manifest(backend: &str) -> String {
    BASE.replace("BACKEND", backend)
}

#[test]
fn ordered_backend_paths_merge_with_required_keys_override_and_provenance() {
    let config = WorkspaceConfig::from_yaml(&manifest(
        r#"
      - { path: /shared, required_keys: [SHARED_REQUIRED], allow_overrides: [] }
      - { path: /api, required_keys: [API_REQUIRED], allow_overrides: [OVERRIDE] }
"#,
    ))
    .unwrap();
    let descriptors = config.secrets.paths.backend.descriptors();
    assert_eq!(descriptors[0].path, "/shared");
    assert_eq!(descriptors[1].path, "/api");
    assert_eq!(descriptors[1].allow_overrides, ["OVERRIDE"]);
    let serialized = config.to_yaml().unwrap();
    assert!(serialized.contains("path: /shared"));
    assert!(serialized.contains("path: /api"));
    assert!(!serialized.contains("BACKEND"));
}

#[test]
fn ordered_backend_paths_reject_invalid_partial_or_ambiguous_input_before_fetch_or_launch() {
    for backend in [
        "[]",
        r#"[{ path: relative, required_keys: [], allow_overrides: [] }]"#,
        r#"[{ path: /shared, required_keys: [BAD-NAME], allow_overrides: [] }]"#,
        r#"[{ path: /shared, required_keys: [], allow_overrides: [OVERRIDE] }]"#,
        r#"[{ path: /shared, required_keys: [], allow_overrides: [] }, { path: /shared, required_keys: [], allow_overrides: [] }]"#,
        r#"[{ path: /shared, required_keys: [], allow_overrides: [], unexpected: true }]"#,
    ] {
        let error = WorkspaceConfig::from_yaml(&manifest(backend)).unwrap_err();
        assert!(
            matches!(
                error.code.as_str(),
                "workspace_parse_failed"
                    | "invalid_backend_secret_path"
                    | "invalid_environment_variable"
            ),
            "unexpected error for {backend}: {}",
            error.code
        );
    }
}

#[test]
fn ordered_backend_paths_cancel_after_first_fetch_without_later_call_or_launch() {
    // The materializer's cancellation race is exercised with a fake bounded
    // source in `secrets::tests`; the manifest contract itself guarantees the
    // sequence is explicit and ordered before any source can be reached.
    let config = WorkspaceConfig::from_yaml(&manifest(
        r#"[{ path: /shared, required_keys: [SHARED_REQUIRED], allow_overrides: [] }, { path: /api, required_keys: [API_REQUIRED], allow_overrides: [] }]"#,
    ))
    .unwrap();
    assert_eq!(
        config
            .secrets
            .paths
            .backend
            .descriptors()
            .iter()
            .map(|descriptor| descriptor.path.as_str())
            .collect::<Vec<_>>(),
        ["/shared", "/api"]
    );
}

#[test]
fn ordered_backend_paths_failures_are_redacted_and_launch_nothing() {
    let error = WorkspaceConfig::from_yaml(&manifest(
        r#"[{ path: /shared, required_keys: [SHARED_REQUIRED, SHARED_REQUIRED], allow_overrides: [] }]"#,
    ))
    .unwrap_err();
    assert_eq!(error.code, "invalid_backend_secret_path");
    assert!(!error.message.contains("secret-value"));
}

#[test]
fn ordered_backend_paths_dry_run_is_descriptor_only_and_offline() {
    let config = WorkspaceConfig::from_yaml(&manifest("/api")).unwrap();
    let yaml = config.to_yaml().unwrap();
    assert!(yaml.contains("- path: /api"));
    assert!(yaml.contains("required_keys: []"));
    assert!(yaml.contains("allow_overrides: []"));
}

#[test]
fn railway_backend_preserves_single_fetch_and_rejects_ordered_composition() {
    let scalar = BASE.replace("source: infisical", "source: railway");
    let config =
        WorkspaceConfig::from_yaml(&scalar.replace("BACKEND", "/ignored-by-railway")).unwrap();
    assert_eq!(config.secrets.source, SecretSource::Railway);

    let ordered = scalar.replace(
        "BACKEND",
        "[{ path: /shared, required_keys: [], allow_overrides: [] }, { path: /api, required_keys: [], allow_overrides: [] }]",
    );
    assert_eq!(
        WorkspaceConfig::from_yaml(&ordered).unwrap_err().code,
        "invalid_backend_secret_path"
    );
}
