#![cfg(unix)]

use std::fs;
use std::path::Path;

use repobox_core::config::RepoboxConfig;
use repobox_core::workspace::WorkspaceConfig;

const IMAGE_DIGEST: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn fixture_workspace_yaml() -> String {
    fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/neura-workspace/repobox.workspace.yml"),
    )
    .expect("read committed workspace fixture")
}

fn workspace_with_image_binding() -> String {
    fixture_workspace_yaml().replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    image:\n      registry: ghcr.io\n      repository: platform/api\n      digest: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n    publishes:\n",
        1,
    )
}

#[test]
fn image_bindings_never_enter_legacy_config_services() {
    let directory = tempfile::tempdir().expect("temp workspace");
    // The committed manifest is the real Neura one and declares `frontend`
    // at `../neura-frontend`, a sibling of the workspace. At the tempdir
    // root that sibling would be `/tmp/neura-frontend`, shared by every test
    // on the machine, so the member is re-pointed inside the tempdir and given
    // a checkout — `stack up` refuses a member whose `path` is not a directory.
    // The `..` form is covered by `tests/workspace_member_paths.rs`.
    let workspace_yaml = workspace_with_image_binding()
        .replace("path: ../neura-frontend", "path: neura-frontend");
    fs::create_dir_all(directory.path().join("neura-frontend")).expect("frontend member");
    fs::write(
        directory.path().join("repobox.workspace.yml"),
        &workspace_yaml,
    )
    .expect("write workspace manifest");
    fs::write(
        directory.path().join(".repobox.yml"),
        r#"version: 1
project:
  id: 6baa4e7c-0110-4990-a328-d08f4f393f23
  name: image-legacy-guard
runtime:
  driver: native
  native:
    command: ["true"]
services: {}
"#,
    )
    .expect("write legacy project config");

    let workspace =
        WorkspaceConfig::from_yaml(&workspace_yaml).expect("parse workspace image binding");
    let image = workspace
        .bindings
        .get("api")
        .and_then(|binding| binding.image.as_ref())
        .expect("api image binding loaded from the workspace manifest");
    assert_eq!(image.registry, "ghcr.io");
    assert_eq!(image.repository, "platform/api");
    assert_eq!(image.digest.as_deref(), Some(IMAGE_DIGEST));

    let legacy = RepoboxConfig::load(&directory.path().join(".repobox.yml"))
        .expect("load legacy project config");
    assert!(
        !legacy.services.contains_key("api"),
        "workspace image bindings must stay off the legacy .repobox.yml services map"
    );
    assert!(legacy.services.is_empty());
    assert!(
        !workspace_yaml.contains("services:\n  api:"),
        "fixture must not declare the image binding under a legacy services key"
    );
}
