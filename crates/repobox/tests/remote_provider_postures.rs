#![cfg(unix)]

//! Issue #252: the two remote surfaces — `stack list --remote` and
//! `stack prune` — each span Modal and Xata, and they used to share one
//! credential gate. A posture carrying only Modal's credentials refused the
//! whole surface (`xata_api_key_missing`, exit 4) and reported nothing at all,
//! which made the golden-dogfood teardown proof unexecutable under the
//! Modal-only posture the same runbook prescribes.
//!
//! Every test here pins a credential posture by name and asserts what each
//! surface listed, what it reaped, what it reported skipped and by which
//! variable, and its exit code. No Modal or Xata call is ever made: the Modal
//! half runs against the stub sidecar seam (`REPOBOX_MODAL_SIDECAR`) and this
//! machine's own launch records, and the Xata half is never reached — which is
//! the point.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use chrono::{Duration, Utc};
use repobox_core::paths::RepoboxPaths;
use repobox_runtime_modal::{HostedRecord, record_path, write_hosted_record};
use serde_json::Value;
use uuid::Uuid;

const ENVIRONMENT: &str = "feature/posture";
const WORKSPACE_ID: &str = "0a6d2cb9-23ea-4b7f-a74f-70855a32e681";

/// Obviously-fake token values. Presence is the only thing the posture gate
/// reads; the stub sidecar never authenticates against anything.
const MODAL_TOKEN_ID_FIXTURE: &str = "as-modal-token-id-fixture";
const MODAL_TOKEN_SECRET_FIXTURE: &str = "as-modal-token-secret-fixture";

/// A workspace carrying a full `state.postgres.branch` Xata descriptor, so the
/// remote surfaces resolve their targets from configuration and stop at the
/// *credential* gate rather than at a missing registry. That is the posture
/// #252 reports.
const MANIFEST: &str = r#"version: 1
workspace:
  id: 0a6d2cb9-23ea-4b7f-a74f-70855a32e681
  name: remote-postures
members:
  - { name: backend, repo: abhirupghosh/remote-postures, path: ., git: { base_branch: main } }
data:
  base_environment: preprod
bindings:
  api:
    member: backend
    role: http
    shared: { url: https://api.preprod.abhirupghosh.com, health: /health }
    local: { exec: [sh, -c, "exit 0"], url: "http://127.0.0.1:8000", health: /health }
    consumes: [postgres]
state:
  postgres:
    default_mode: local
    branch:
      provider: xata
      organization: 4pki1d
      project: prj_oqn12ctbsl58t7ovdg9l5ajomk
      base_branch: preprod
      region: us-west-2
      instance_type: xata.small
      postgres_version: "18"
      replicas: 1
      runtime_role: pepper_app
    local: { image: "pgvector/pgvector:pg18", host_port: 16432, container_port: 5432, command: [postgres] }
    env: { DATABASE_URL: pooled }
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
  generated_stable: []
  overrides: {}
"#;

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self::with_manifest(MANIFEST)
    }

    /// The same workspace with no `state.postgres.branch` at all — a hosted-only
    /// checkout, which resolves no Xata registry and so stops at the
    /// *configuration* gate rather than the credential one.
    fn without_a_xata_registry() -> Self {
        let start = MANIFEST.find("    branch:\n").expect("a branch descriptor");
        let end = start
            + MANIFEST[start..]
                .find("    local:")
                .expect("a local descriptor");
        let mut manifest = MANIFEST.to_owned();
        manifest.replace_range(start..end, "");
        Self::with_manifest(&manifest)
    }

    /// A checkout with no workspace manifest and no `.repobox.yml` at all —
    /// issue #276's posture. It resolves no registry of either kind, so the
    /// refusal it stops at is `config_not_found` rather than the
    /// `workspace_branch_xata_invalid` a manifest without a branch descriptor
    /// raises.
    fn without_any_registry() -> Self {
        Self::new_checkout(None)
    }

    /// A `.repobox.yml` project that resolves a registry but declares no Xata
    /// service, so `xata_targets` refuses with `provider_operation_unsupported`
    /// — the third refusal `xata_registry_absent` reads as *no Xata registry is
    /// configured here*, and the only one that gets there with a config that
    /// parsed.
    fn with_no_xata_service() -> Self {
        let fixture = Self::new_checkout(None);
        fs::write(
            fixture.path().join(".repobox.yml"),
            concat!(
                "version: 1\n",
                "project:\n",
                "  id: 5aad83aa-da89-433a-9800-7e7da5bb032e\n",
                "  name: no-xata-service\n",
                "  git: { base_branch: main }\n",
                "runtime:\n",
                "  driver: native\n",
                "  native:\n",
                "    command: [sh, -c, \"exit 0\"]\n",
                "    interactive: true\n",
                "    working_directory: .\n",
                "services: {}\n",
                "data: { allow_copy: false }\n",
                "agents: { claude: true, codex: true }\n",
            ),
        )
        .unwrap();
        fixture
    }

    fn with_manifest(manifest: &str) -> Self {
        Self::new_checkout(Some(manifest))
    }

    fn new_checkout(manifest: Option<&str>) -> Self {
        let directory = tempfile::tempdir().expect("posture fixture");
        let root = directory.path();
        let init = std::process::Command::new("git")
            .current_dir(root)
            .args(["init", "-q", "-b", ENVIRONMENT, "."])
            .status()
            .expect("git init");
        assert!(init.success(), "git init failed for the posture fixture");
        if let Some(manifest) = manifest {
            fs::write(root.join("repobox.workspace.yml"), manifest).unwrap();
        }
        Self { directory }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn paths(&self) -> RepoboxPaths {
        #[cfg(target_os = "macos")]
        {
            let support = self
                .path()
                .join(".test-home/Library/Application Support/dev.abhirupghosh.repobox");
            return RepoboxPaths {
                config_dir: support.clone(),
                state_dir: support,
                cache_dir: self
                    .path()
                    .join(".test-home/Library/Caches/dev.abhirupghosh.repobox"),
            };
        }
        #[cfg(not(target_os = "macos"))]
        RepoboxPaths {
            config_dir: self.path().join(".test-xdg/config/repobox"),
            state_dir: self.path().join(".test-xdg/state/repobox"),
            cache_dir: self.path().join(".test-xdg/cache/repobox"),
        }
    }

    /// A stub sidecar whose `terminate` answers exactly as the Python one does
    /// for a proven kill. Nothing here reaches Modal.
    fn sidecar(&self) -> PathBuf {
        let path = self.path().join("stub-sidecar");
        fs::write(
            &path,
            concat!(
                "#!/bin/sh\ncat >/dev/null\ncase \"$1\" in\n",
                "  terminate) printf '{\"ok\":true,\"verb\":\"terminate\",\"sandbox_id\":\"sb-proven\",\"already_gone\":false}\\n' ;;\n",
                "  *) printf '{\"ok\":false,\"error\":\"unsupported stub verb\"}\\n'; exit 1 ;;\nesac\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The binary under a pinned credential posture.
    ///
    /// `HOME` is redirected into the fixture, so `~/.modal.toml` cannot exist
    /// and the developer's own profile file cannot decide which branch a test
    /// takes. The Xata names are cleared explicitly for the same reason.
    fn command(&self, modal: bool) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_repobox"));
        command
            .current_dir(self.path())
            .env("HOME", self.path().join(".test-home"))
            .env("XDG_CONFIG_HOME", self.path().join(".test-xdg/config"))
            .env("XDG_STATE_HOME", self.path().join(".test-xdg/state"))
            .env("XDG_CACHE_HOME", self.path().join(".test-xdg/cache"))
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            .env("REPOBOX_MODAL_SIDECAR", self.sidecar())
            .env_remove("REPOBOX_ENV")
            .env_remove("MODAL_CONFIG_PATH")
            .env_remove("XATA_API_KEY")
            .env_remove("REPOBOX_XATA_API_KEY");
        if modal {
            command
                .env("MODAL_TOKEN_ID", MODAL_TOKEN_ID_FIXTURE)
                .env("MODAL_TOKEN_SECRET", MODAL_TOKEN_SECRET_FIXTURE);
        } else {
            command
                .env_remove("MODAL_TOKEN_ID")
                .env_remove("MODAL_TOKEN_SECRET");
        }
        command
    }

    fn list_remote(&self, modal: bool) -> std::process::Output {
        self.command(modal)
            .args(["stack", "list", "--remote", "--json", "--no-input"])
            .output()
            .expect("run stack list --remote")
    }

    fn prune(&self, modal: bool, extra: &[&str]) -> std::process::Output {
        self.command(modal)
            .args(["stack", "prune", "--older-than", "8760h"])
            .args(extra)
            .args(["--json", "--no-input"])
            .output()
            .expect("run stack prune")
    }

    /// Seed one launch record, dated relative to now.
    fn seed(&self, launch_id: &str, expires_in: Duration) -> PathBuf {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let mut record = HostedRecord::reservation_for(
            repobox_runtime_modal::PROVIDER,
            format!("rbx-{launch_id}"),
            workspace_id,
            ENVIRONMENT,
        );
        record.sandbox_id = Some("sb-proven".to_owned());
        record.expires_at = Utc::now() + expires_in;
        let path = record_path(&self.paths(), workspace_id, ENVIRONMENT, launch_id);
        write_hosted_record(&path, &record).expect("seed hosted record");
        path
    }
}

/// Every JSON document on stdout: the stream events, then the one-shot
/// envelope.
fn stream(output: &std::process::Output) -> Vec<Value> {
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .map(|value| value.expect("JSON stdout value"))
        .collect()
}

fn events(output: &std::process::Output, name: &str) -> Vec<Value> {
    stream(output)
        .into_iter()
        .filter(|envelope| envelope["event"] == name)
        .map(|envelope| envelope["data"].clone())
        .collect()
}

/// The one-shot envelope's `data`: the last document on stdout that carries no
/// `event`.
fn data(output: &std::process::Output) -> Value {
    stream(output)
        .into_iter()
        .rev()
        .find(|envelope| envelope["event"].is_null())
        .unwrap_or_else(|| {
            panic!(
                "no one-shot envelope in {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })["data"]
        .clone()
}

/// The skipped entry for one provider, or a panic naming what was reported
/// instead.
fn skipped(data: &Value, provider: &str) -> Value {
    data["skipped_providers"]
        .as_array()
        .unwrap_or_else(|| panic!("skipped_providers array in {data}"))
        .iter()
        .find(|entry| entry["provider"] == provider)
        .unwrap_or_else(|| panic!("`{provider}` reported skipped in {data}"))
        .clone()
}

/// #252's own repro. With Modal credentials present by name and no Xata key,
/// the listing answers from the Modal surface instead of refusing both.
#[test]
fn a_modal_only_posture_lists_the_hosted_surface_and_names_the_absent_xata_key() {
    let fixture = Fixture::new();
    fixture.seed("live-one", Duration::hours(5));
    fixture.seed("expired-one", -Duration::hours(1));

    let output = fixture.list_remote(true);

    assert_eq!(
        output.status.code(),
        Some(0),
        "a posture carrying one provider's credential must not refuse the other's surface: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = &data(&output);
    assert_eq!(data["providers"], serde_json::json!(["modal"]));
    assert_eq!(
        skipped(data, "xata"),
        serde_json::json!({
            "provider": "xata",
            "code": "xata_api_key_missing",
            "missing": ["REPOBOX_XATA_API_KEY", "XATA_API_KEY"],
        }),
        "the skipped surface must name the variables that would have reached it"
    );

    let sandboxes = data["hosted"]["sandboxes"]
        .as_array()
        .expect("the hosted surface listed its records");
    let listed = sandboxes
        .iter()
        .map(|row| {
            (
                row["launch_id"].as_str().unwrap(),
                row["state"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        [("expired-one", "expired"), ("live-one", "live")],
        "every recorded sandbox is listed, classified by its own expiry"
    );
    assert!(
        sandboxes
            .iter()
            .all(|row| row["sandbox_name"].as_str().unwrap().starts_with("rbx-")),
        "the teardown proof reads sandbox names, so the listing has to carry them"
    );

    // The Xata half is reported as unknown, not as a different shape.
    for key in ["branches", "provider", "targets"] {
        assert_eq!(data[key], Value::Null, "`{key}` must be null, not absent");
    }
    assert_eq!(data["xata_unavailable"], "xata_api_key_missing");
}

/// The other half of the teardown proof: after a `stack down`, the same
/// Modal-only posture must be able to show that no sandbox with the prefix is
/// left. An empty machine is exit 0 and an empty list, not a refusal.
#[test]
fn a_modal_only_listing_on_a_clean_machine_is_an_empty_list_not_a_refusal() {
    let fixture = Fixture::new();

    let output = fixture.list_remote(true);

    assert_eq!(output.status.code(), Some(0));
    let data = &data(&output);
    assert_eq!(data["hosted"]["sandboxes"], serde_json::json!([]));
    assert_eq!(skipped(data, "xata")["code"], "xata_api_key_missing");
}

/// Run B's observation, as its own case: the hosted reap had a planted expiry
/// to reap and a `--dry-run` that planned it, and the `--yes` run still exited
/// 4 and reaped nothing because the *other* provider's key was absent.
#[test]
fn a_modal_only_prune_performs_the_hosted_reap_and_names_the_absent_xata_key() {
    let fixture = Fixture::new();
    let expired = fixture.seed("expired-one", -Duration::hours(1));
    let live = fixture.seed("live-one", Duration::hours(5));

    let planned = fixture.prune(true, &["--dry-run"]);
    assert_eq!(planned.status.code(), Some(0));
    assert_eq!(
        events(&planned, "hosted_reap_planned").len(),
        1,
        "the dry run plans the expired record and only that one"
    );
    assert!(events(&planned, "hosted_reaped").is_empty());
    assert!(expired.exists(), "a dry run must not reap");

    let output = fixture.prune(true, &["--yes"]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "the reap the dry run planned must actually run: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reaped = events(&output, "hosted_reaped");
    assert_eq!(reaped.len(), 1, "the planted expiry was reaped");
    assert_eq!(reaped[0]["record_deleted"], true);
    assert!(!expired.exists(), "the expired record was cleared");
    assert!(live.exists(), "a live launch is never reaped");

    let data = &data(&output);
    assert_eq!(data["providers"], serde_json::json!(["modal"]));
    assert_eq!(
        skipped(data, "xata"),
        serde_json::json!({
            "provider": "xata",
            "code": "xata_api_key_missing",
            "missing": ["REPOBOX_XATA_API_KEY", "XATA_API_KEY"],
        })
    );
    assert_eq!(data["hosted"]["reaped"].as_array().unwrap().len(), 1);
    for key in ["deleted", "reconciled_absent", "targets", "provider"] {
        assert_eq!(data[key], Value::Null, "`{key}` must be null, not absent");
    }
}

/// The guard the per-provider skip must not weaken: a Xata half that was never
/// consulted must never be reported as a Xata half that selected nothing, and
/// the hosted skip must not widen what the Xata half would have reaped.
#[test]
fn a_skipped_xata_half_is_reported_unknown_and_never_as_a_zero() {
    let fixture = Fixture::new();
    fixture.seed("expired-one", -Duration::hours(1));

    let output = fixture.prune(true, &["--yes"]);
    let data = &data(&output);

    assert_eq!(data["deleted"], Value::Null, "never a fake zero");
    assert_eq!(data["reconciled_absent"], Value::Null);
    assert!(
        events(&output, "prune_selected").is_empty() && events(&output, "prune_deleted").is_empty(),
        "a surface that was not consulted emits none of its events"
    );
}

/// A posture carrying neither credential still refuses, with the same code and
/// the same exit status it always had — and the machine-wide billing backstop
/// still runs before the refusal, because there is no other provider here to
/// defer it to.
#[test]
fn a_posture_carrying_neither_credential_still_refuses_with_exit_four() {
    let fixture = Fixture::new();
    let expired = fixture.seed("expired-one", -Duration::hours(1));

    let listed = fixture.list_remote(false);
    assert_eq!(listed.status.code(), Some(4));
    assert!(listed.stdout.is_empty(), "nothing may be listed");
    let error: Value = serde_json::from_slice(&listed.stderr).expect("JSON error envelope");
    assert_eq!(error["error"]["code"], "xata_api_key_missing");

    let pruned = fixture.prune(false, &["--yes"]);
    assert_eq!(pruned.status.code(), Some(4));
    let error: Value = serde_json::from_slice(&pruned.stderr).expect("JSON error envelope");
    assert_eq!(error["error"]["code"], "xata_api_key_missing");
    assert_eq!(
        events(&pruned, "hosted_reaped").len(),
        1,
        "refusing before the backstop ran is the regression the 2026-08-30 audit filed"
    );
    assert!(!expired.exists());
}

/// The configuration gate, per provider too. A hosted-only checkout configures
/// no Xata registry, and the hosted listing needs none: it reads this machine's
/// own records. The refusal that would have been raised still travels on the
/// envelope, so a real configuration error is reported rather than buried.
#[test]
fn a_checkout_with_no_xata_registry_still_lists_the_hosted_surface() {
    let fixture = Fixture::without_a_xata_registry();
    fixture.seed("live-one", Duration::hours(5));

    let output = fixture.list_remote(true);

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed = data(&output);
    assert_eq!(listed["providers"], serde_json::json!(["modal"]));
    assert_eq!(
        listed["hosted"]["sandboxes"]
            .as_array()
            .expect("a hosted listing")
            .len(),
        1
    );
    let skip = skipped(&listed, "xata");
    assert_eq!(
        skip["code"], "workspace_branch_xata_invalid",
        "a configuration refusal travels as itself, not as a missing key: {listed}"
    );
    assert_eq!(
        skip["missing"],
        serde_json::json!([]),
        "no variable would have fixed it, so none is suggested"
    );
    assert_eq!(listed["xata_unavailable"], "workspace_branch_xata_invalid");

    // Without a Modal credential there is no surface left, so it refuses as it
    // always did.
    let refused = fixture.list_remote(false);
    assert_eq!(refused.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&refused.stderr).expect("JSON error envelope");
    assert_eq!(error["error"]["code"], "workspace_branch_xata_invalid");
}

/// #276's own repro. The pin-bump lane ran both remote surfaces on a checkout
/// with no manifest: the listing exited 0 and reported the Xata surface skipped
/// with `config_not_found`, and the prune exited 3 with the same code and
/// reaped nothing. A machine that holds no hosted record has *answered* the
/// question the reap asks — nothing here is billing — and that is the same
/// answer the listing gives at exit 0.
#[test]
fn a_clean_machine_with_no_registry_reaps_nothing_at_exit_zero_just_as_it_lists_nothing() {
    // Every refusal `xata_registry_absent` reads as *no Xata registry is
    // configured here* takes this divert, so every one of them is asserted:
    // no config at all, a manifest with no `state.postgres.branch`, and a
    // project config declaring no Xata service.
    for (fixture, code) in [
        (Fixture::without_any_registry(), "config_not_found"),
        (
            Fixture::without_a_xata_registry(),
            "workspace_branch_xata_invalid",
        ),
        (
            Fixture::with_no_xata_service(),
            "provider_operation_unsupported",
        ),
    ] {
        a_clean_machine_reaps_nothing_at_exit_zero(&fixture, code);
    }
}

fn a_clean_machine_reaps_nothing_at_exit_zero(fixture: &Fixture, code: &str) {
    let output = fixture.prune(true, &["--yes"]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "the posture the listing answers at exit 0 must not refuse the prune: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = &data(&output);
    assert_eq!(data["providers"], serde_json::json!(["modal"]));
    assert_eq!(data["hosted"]["reaped"], serde_json::json!([]));
    assert_eq!(
        skipped(data, "xata"),
        serde_json::json!({
            "provider": "xata",
            "code": code,
            "missing": [],
        }),
        "no variable would have reached the Xata surface, so none is suggested"
    );
    assert_eq!(data["xata_unavailable"], code);
    for key in ["deleted", "reconciled_absent", "targets", "provider"] {
        assert_eq!(data[key], Value::Null, "`{key}` must be null, not absent");
    }
}

/// The same posture with something to reap: the hosted half does its work, the
/// Xata half is named skipped by its configuration refusal, and the exit is 0.
#[test]
fn a_checkout_with_no_registry_still_reaps_the_hosted_surface() {
    let fixture = Fixture::without_any_registry();
    let expired = fixture.seed("expired-one", -Duration::hours(1));
    let live = fixture.seed("live-one", Duration::hours(5));

    let planned = fixture.prune(true, &["--dry-run"]);
    assert_eq!(
        planned.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&planned.stderr)
    );
    assert_eq!(
        events(&planned, "hosted_reap_planned").len(),
        1,
        "the dry run plans the expired record and only that one"
    );
    assert!(expired.exists(), "a dry run must not reap");
    assert_eq!(data(&planned)["xata_unavailable"], "config_not_found");

    let output = fixture.prune(true, &["--yes"]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reaped = events(&output, "hosted_reaped");
    assert_eq!(reaped.len(), 1, "the planted expiry was reaped");
    assert_eq!(reaped[0]["record_deleted"], true);
    assert!(!expired.exists(), "the expired record was cleared");
    assert!(live.exists(), "a live launch is never reaped");
    assert_eq!(skipped(&data(&output), "xata")["code"], "config_not_found");
}

/// The divergence #276 filed, stated as the invariant that closes it: on this
/// posture the two remote surfaces must report the same providers, the same
/// skipped surfaces, and the same exit status. They are per-provider by the
/// same rule or they are not per-provider at all.
#[test]
fn both_remote_surfaces_agree_on_a_checkout_with_no_registry() {
    // A machine holding a record and a machine holding none: the divergence was
    // reported on the second, and a parity that only held on the first would
    // have missed it. Asserted for every refusal that takes the divert.
    for (fixture, code) in [
        (Fixture::without_any_registry(), "config_not_found"),
        (
            Fixture::without_a_xata_registry(),
            "workspace_branch_xata_invalid",
        ),
        (
            Fixture::with_no_xata_service(),
            "provider_operation_unsupported",
        ),
    ] {
        surfaces_agree(&fixture, code);
        fixture.seed("live-one", Duration::hours(5));
        surfaces_agree(&fixture, code);
    }
}

fn surfaces_agree(fixture: &Fixture, code: &str) {
    let listed = fixture.list_remote(true);
    // `--dry-run` so the comparison reads the same machine twice; what the
    // reap does when it is not a dry run is pinned by the test above.
    let pruned = fixture.prune(true, &["--dry-run"]);

    assert_eq!(listed.status.code(), pruned.status.code());
    assert_eq!(listed.status.code(), Some(0));
    let listed = data(&listed);
    let pruned = data(&pruned);
    assert_eq!(
        listed["providers"], pruned["providers"],
        "the surfaces disagreed about which providers this posture reaches"
    );
    assert_eq!(
        listed["skipped_providers"], pruned["skipped_providers"],
        "the surfaces disagreed about which providers this posture skips"
    );
    assert_eq!(listed["xata_unavailable"], pruned["xata_unavailable"]);
    assert_eq!(pruned["xata_unavailable"], code);
}

/// The one axis on which the two surfaces still differ, pinned so the parity
/// above is never read as covering it. Without a Modal credential the listing
/// has nothing to show and refuses, while the prune reaps anyway: ADR 0001 §9's
/// backstop is the reason the hosted-only prune exists at all, and a sandbox
/// billing right now has no other reaper on this machine. Withholding a listing
/// costs nothing; skipping the reap costs money.
#[test]
fn without_a_modal_credential_the_listing_refuses_but_the_backstop_still_reaps() {
    let fixture = Fixture::without_any_registry();
    let expired = fixture.seed("expired-one", -Duration::hours(1));

    let listed = fixture.list_remote(false);
    assert_eq!(listed.status.code(), Some(3));
    assert!(listed.stdout.is_empty(), "nothing may be listed");
    let error: Value = serde_json::from_slice(&listed.stderr).expect("JSON error envelope");
    assert_eq!(error["error"]["code"], "config_not_found");

    let pruned = fixture.prune(false, &["--yes"]);
    assert_eq!(
        pruned.status.code(),
        Some(0),
        "the machine-wide backstop is not withheld for want of the other surface: {}",
        String::from_utf8_lossy(&pruned.stderr)
    );
    assert_eq!(
        events(&pruned, "hosted_reaped").len(),
        1,
        "refusing before the backstop ran is the regression the 2026-08-30 audit filed"
    );
    assert!(!expired.exists());
    assert_eq!(data(&pruned)["xata_unavailable"], "config_not_found");
}

/// The Xata half's blast radius is untouched by any of this: a surface that was
/// never consulted still reports unknown rather than zero, and still emits none
/// of its own events, on the configuration gate exactly as on the credential
/// one.
#[test]
fn a_xata_half_skipped_by_configuration_is_also_reported_unknown_and_never_as_a_zero() {
    let fixture = Fixture::without_any_registry();
    fixture.seed("expired-one", -Duration::hours(1));

    let output = fixture.prune(true, &["--yes"]);
    let data = &data(&output);

    assert_eq!(data["deleted"], Value::Null, "never a fake zero");
    assert_eq!(data["reconciled_absent"], Value::Null);
    assert!(
        events(&output, "prune_selected").is_empty() && events(&output, "prune_deleted").is_empty(),
        "a surface that was not consulted emits none of its events"
    );
}
