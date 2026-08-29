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

use repobox_core::workspace::{StampRunnerConfig, WorkspaceConfig};
use serde_yaml_ng::Value;

/// The copyable reference manifest: a complete, valid document a reader is
/// meant to lift straight into their own workspace.
const REFERENCE_DOC: &str = "docs/configuration.md";

/// The quickstart's worked example, which is also the workspace its command
/// blocks were executed against. A reader following that page copies this
/// manifest before running anything, so a version repobox cannot load breaks
/// the page at step one.
const QUICKSTART_DOC: &str = "docs/stack-quickstart.md";

/// Manifests a reader is told to copy verbatim, and which must therefore load.
const COPYABLE_MANIFEST_DOCS: &[&str] = &[REFERENCE_DOC, QUICKSTART_DOC];

/// Every document carrying a workspace manifest, including illustrative ones.
///
/// The design-doc sketch in `sandboxed-stacks.md` is deliberately not a
/// document repobox can load — its workspace `id` is elided and its `branch:`
/// block is abbreviated — so it is held to using current field names rather
/// than to parsing.
const DOCS_WITH_MANIFESTS: &[&str] = &[
    REFERENCE_DOC,
    QUICKSTART_DOC,
    "docs/features/sandboxed-stacks.md",
];

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The `state.*.local` field names, read out of the manifest schema the parser
/// generates from `StateLocalConfig` itself.
///
/// Restating them here would give a test about documentation drift its own
/// drift-prone copy of the thing it checks. Deriving them also means a field
/// added to the struct is legal in the docs the moment it exists, rather than
/// when someone remembers to extend a list.
fn local_state_field_names() -> BTreeSet<String> {
    let schema = WorkspaceConfig::json_schema();
    let properties = schema
        .get("$defs")
        .and_then(|defs| defs.get("StateLocalConfig"))
        .and_then(|local| local.get("properties"))
        .and_then(serde_json::Value::as_object)
        .expect("the manifest schema describes StateLocalConfig's properties");
    let names = properties.keys().cloned().collect::<BTreeSet<_>>();
    assert!(
        !names.is_empty(),
        "StateLocalConfig has no schema properties; this test would then accept anything"
    );
    names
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

const NEURA_FIXTURE: &str =
    "crates/repobox/tests/fixtures/neura-workspace/repobox.workspace.yml";

/// A fenced YAML block that documents an optional fragment, not a full
/// copyable workspace. Those fences must stay out of any `workspace:`+`state:`
/// example so old `deny_unknown_fields` parsers can still load the copyable
/// manifests.
fn documented_optional_fragment(document: &str, key: &str) -> String {
    let source = fs::read_to_string(repository_root().join(document))
        .unwrap_or_else(|error| panic!("read {document}: {error}"));
    source
        .split("```yaml\n")
        .skip(1)
        .filter_map(|fence| fence.split_once("```").map(|(body, _)| body))
        .find(|body| {
            body.contains(key) && !body.contains("\nworkspace:\n") && !body.contains("\nstate:\n")
        })
        .unwrap_or_else(|| panic!("{document} has no optional `{key}` fragment"))
        .to_owned()
}

/// A reader who copies a manifest we present as copyable must get a workspace
/// repobox loads, not a parse error naming a field the schema retired.
#[test]
fn every_copyable_manifest_is_one_repobox_accepts() {
    for document in COPYABLE_MANIFEST_DOCS {
        let manifest = documented_manifest(document);

        if let Err(error) = WorkspaceConfig::from_yaml(&manifest) {
            panic!(
                "the manifest documented in {document} is not loadable: {}\n\
                 Copying it into a workspace fails the same way. Update the example \
                 alongside the schema change that invalidated it.",
                error.message
            );
        }
    }
}

/// The sketch cannot be parsed, but its `state.*.local` blocks can still be
/// held to the field names the schema actually has.
#[test]
fn every_documented_local_state_block_uses_the_current_field_names() {
    let allowed = local_state_field_names();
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
                .map(str::to_owned)
                .collect::<BTreeSet<_>>();
            let retired = declared.difference(&allowed).collect::<Vec<_>>();
            assert!(
                retired.is_empty(),
                "{document}: state.{}.local declares {retired:?}, which the schema does not have. \
                 StateLocalConfig takes {:?}.",
                name.as_str().unwrap_or("<non-string>"),
                allowed.iter().collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn copyable_manifests_and_the_neura_fixture_omit_stamp_runner() {
    for document in COPYABLE_MANIFEST_DOCS {
        let manifest = documented_manifest(document);
        assert!(
            !manifest.contains("stamp_runner"),
            "{document} copyable workspace:+state: fence must omit stamp_runner"
        );
        WorkspaceConfig::from_yaml(&manifest).expect("copyable manifest stays loadable");
    }
    let fixture = fs::read_to_string(repository_root().join(NEURA_FIXTURE))
        .unwrap_or_else(|error| panic!("read {NEURA_FIXTURE}: {error}"));
    assert!(
        !fixture.contains("stamp_runner"),
        "committed Neura fixture must omit stamp_runner"
    );
}

#[test]
fn stamp_runner_is_documented_as_its_own_fragment() {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DocumentedStampRunner {
        stamp_runner: StampRunnerConfig,
    }
    let fragment = documented_optional_fragment(REFERENCE_DOC, "stamp_runner:");
    let parsed: DocumentedStampRunner = serde_yaml_ng::from_str(&fragment)
        .unwrap_or_else(|error| panic!("stamp_runner fragment must parse: {error}"));
    assert!(!parsed.stamp_runner.member.is_empty());
    assert!(!parsed.stamp_runner.package.is_empty());

    for unknown in ["uv_package: demo", "interpreter: python", "argv: [python]"] {
        let invalid = format!("member: backend\npackage: demo-api\n{unknown}\n");
        assert!(
            serde_yaml_ng::from_str::<StampRunnerConfig>(&invalid).is_err(),
            "unknown inner field must fail: {unknown}"
        );
    }
}
