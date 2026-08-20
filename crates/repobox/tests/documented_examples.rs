//! The workspace manifests in `docs/` are checked against the parser they claim
//! to describe, so a schema change cannot leave the documentation behind.
//!
//! Both examples silently stopped parsing when `state.*.local` was renamed from
//! `port`/`args` to `host_port`/`container_port`/`command`, and the reference
//! manifest stayed uncopyable until a reader tried it. Nothing failed, because
//! nothing read the docs.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use repobox_core::workspace::WorkspaceConfig;
use serde_yaml_ng::Value;

/// The copyable reference manifest: a complete, valid document a reader is
/// meant to lift straight into their own workspace.
const REFERENCE_DOC: &str = "docs/configuration.md";

/// Every document carrying a workspace manifest, including illustrative ones.
///
/// The design-doc sketch in `sandboxed-stacks.md` is deliberately not a
/// document repobox can load — its workspace `id` is elided and its `branch:`
/// block is abbreviated — so it is held to using current field names rather
/// than to parsing.
const DOCS_WITH_MANIFESTS: &[&str] = &[REFERENCE_DOC, "docs/features/sandboxed-stacks.md"];

/// The complete `state.*.local` key set, which is what drifted.
const LOCAL_STATE_KEYS: &[&str] = &["image", "host_port", "container_port", "command"];

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The first fenced YAML block in `document` that is a workspace manifest.
///
/// Both files contain other YAML fences, so the block is identified by content
/// rather than by position.
fn documented_manifest(document: &str) -> String {
    let source = fs::read_to_string(repository_root().join(document))
        .unwrap_or_else(|error| panic!("read {document}: {error}"));
    let manifest = source
        .split("```yaml\n")
        .skip(1)
        .filter_map(|fence| fence.split_once("```"))
        .map(|(body, _)| body)
        .find(|body| body.contains("\nworkspace:\n") && body.contains("\nstate:\n"))
        .unwrap_or_else(|| panic!("{document} has no fenced workspace manifest"));
    assert!(
        !manifest.trim().is_empty(),
        "{document} workspace manifest fence is empty"
    );
    manifest.to_owned()
}

/// A reader who copies the reference manifest must get a workspace repobox
/// loads, not a parse error naming a field the schema retired.
#[test]
fn the_reference_manifest_is_one_repobox_accepts() {
    let manifest = documented_manifest(REFERENCE_DOC);

    if let Err(error) = WorkspaceConfig::from_yaml(&manifest) {
        panic!(
            "the manifest documented in {REFERENCE_DOC} is not loadable: {}\n\
             Copying it into a workspace fails the same way. Update the example \
             alongside the schema change that invalidated it.",
            error.message
        );
    }
}

/// The sketch cannot be parsed, but its `state.*.local` blocks can still be
/// held to the field names the schema actually has.
#[test]
fn every_documented_local_state_block_uses_the_current_field_names() {
    let allowed = LOCAL_STATE_KEYS.iter().copied().collect::<BTreeSet<_>>();
    for document in DOCS_WITH_MANIFESTS {
        let manifest = documented_manifest(document);
        let parsed: Value = serde_yaml_ng::from_str(&manifest)
            .unwrap_or_else(|error| panic!("{document} manifest is not valid YAML: {error}"));
        let Some(state) = parsed.get("state").and_then(Value::as_mapping) else {
            panic!("{document} manifest declares no state services");
        };
        assert!(!state.is_empty(), "{document} manifest declares no state");

        for (name, service) in state {
            let Some(local) = service.get("local").and_then(Value::as_mapping) else {
                continue;
            };
            let declared = local
                .keys()
                .filter_map(Value::as_str)
                .collect::<BTreeSet<_>>();
            let retired = declared.difference(&allowed).collect::<Vec<_>>();
            assert!(
                retired.is_empty(),
                "{document}: state.{}.local declares {retired:?}, which the schema does not have. \
                 StateLocalConfig takes {LOCAL_STATE_KEYS:?}.",
                name.as_str().unwrap_or("<non-string>")
            );
        }
    }
}
