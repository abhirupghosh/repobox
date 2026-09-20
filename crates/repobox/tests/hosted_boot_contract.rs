#![cfg(unix)]

//! Hermetic coverage for the hosted Modal boot contract.
//!
//! Everything here runs through the stub-sidecar seam (`REPOBOX_MODAL_SIDECAR`)
//! and a fake `infisical` on `PATH`, so a launch is exercised end to end —
//! manifest secrets composition, supervisor control env, the plaintext bundle's
//! lifecycle — without a Modal account or a real vault.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const ENVIRONMENT: &str = "feature/modal";

/// Names the launcher owns end to end.
const CONTROL_NAMES: [&str; 7] = [
    "DEV_LOGIN_ENABLED",
    "DEV_LOGIN_SECRET",
    "MINIO_ROOT_PASSWORD",
    "MINIO_ROOT_USER",
    "NEURA_MODAL_DB",
    "NEURA_SANDBOX_DATA_MODE",
    "NEURA_SANDBOX_STACK",
];

/// Value fixtures the vault hands out; none may appear in any output.
const SECRET_FIXTURES: [&str; 6] = [
    "shared-session-fixture",
    "shared-workos-fixture",
    "shared-client-fixture",
    "api-github-fixture",
    "frontend-npm-fixture",
    "frontend-workos-fixture",
];

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new(secrets_block: &str) -> Self {
        let directory = tempfile::tempdir().expect("fixture directory");
        let path = directory.path();
        // The committed manifest is the real Neura one, so it declares
        // `frontend` at `../neura-frontend` — a sibling of the workspace.
        // With the workspace at the tempdir root that sibling would be
        // `/tmp/neura-frontend`, a path shared by every test on the machine,
        // so the member is re-pointed inside the fixture and given a checkout.
        // `stack up` refuses a member whose `path` is not a directory
        // (`workspace_member_missing`), and nothing here is about that; the
        // `..` form is covered by `tests/workspace_member_paths.rs`.
        fs::create_dir_all(path.join("neura-frontend")).unwrap();
        fs::write(
            path.join("repobox.workspace.yml"),
            manifest(secrets_block)
                .replace("path: ../neura-frontend", "path: neura-frontend"),
        )
        .unwrap();
        let scripts = path.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(scripts.join("modal_neura_start.sh"), "#!/bin/bash\n").unwrap();
        let fixture = Self { directory };
        fixture.write_fake_infisical();
        fixture
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn bin(&self) -> PathBuf {
        let bin = self.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        bin
    }

    /// A vault whose `/shared`, `/api` and `/frontend` payloads are chosen by a
    /// `scenario` file, so one shim serves every case below.
    fn write_fake_infisical(&self) {
        let script = r#"#!/bin/sh
path=''
env_slug=''
for argument in "$@"; do
  case "$argument" in
    --path=*) path=${argument#--path=} ;;
    --env=*) env_slug=${argument#--env=} ;;
  esac
done
printf '%s %s\n' "$env_slug" "$path" >> infisical-calls.log
scenario=$(cat scenario)
case "$scenario:$path" in
  *:/shared)
    case "$scenario" in
      missing_required) printf 'WORKOS_API_KEY=shared-workos-fixture\0WORKOS_CLIENT_ID=shared-client-fixture\0' ;;
      *) printf 'SESSION_COOKIE_PASSWORD=shared-session-fixture\0WORKOS_API_KEY=shared-workos-fixture\0WORKOS_CLIENT_ID=shared-client-fixture\0' ;;
    esac
    ;;
  *:/api) printf 'GITHUB_TOKEN=api-github-fixture\0MODAL_TOKEN_ID=denied-modal-fixture\0UNRELATED_NAME=dropped-fixture\0' ;;
  *:/frontend)
    case "$scenario" in
      divergent) printf 'NPM_TOKEN=frontend-npm-fixture\0WORKOS_API_KEY=frontend-workos-fixture\0' ;;
      *) printf 'NPM_TOKEN=frontend-npm-fixture\0' ;;
    esac
    ;;
  *) printf 'unexpected path %s\n' "$path" >&2; exit 43 ;;
esac
"#;
        executable(&self.bin().join("infisical"), script);
    }

    /// A sidecar that records the injected NAME list and the bundle's mode.
    ///
    /// `dev_login_digest` is a truncated SHA-256 of the injected
    /// `DEV_LOGIN_SECRET`, never the value: it is only ever compared against
    /// another launch's digest, which is how a derived (stable) secret is told
    /// apart from a per-launch random one without a value leaving the sandbox.
    fn write_sidecar(&self, name: &str, create_body: &str) -> PathBuf {
        let path = self.bin().join(name);
        let script = format!(
            r#"#!/usr/bin/env python3
import hashlib, json, os, sys
from pathlib import Path
verb = sys.argv[1]
request = json.load(sys.stdin)
secret_file = os.environ.get("REPOBOX_MODAL_SECRET_FILE")
secret_names = []
secret_mode = None
dev_login_digest = None
if secret_file:
    secret_mode = os.stat(secret_file).st_mode & 0o777
    with open(secret_file, encoding="utf-8") as handle:
        payload = json.load(handle)
    secret_names = sorted(payload)
    if "DEV_LOGIN_SECRET" in payload:
        dev_login_digest = hashlib.sha256(
            payload["DEV_LOGIN_SECRET"].encode("utf-8")
        ).hexdigest()[:16]
    os.unlink(secret_file)
entry = {{"verb": verb, "db_mode": request.get("db_mode"), "stack": request.get("stack"),
          "secret_names": secret_names, "secret_mode": secret_mode,
          "dev_login_digest": dev_login_digest,
          "secret_file_present": secret_file is not None}}
log = Path(__file__).with_suffix(".log")
log.write_text((log.read_text() if log.exists() else "") + json.dumps(entry) + "\n")
if verb == "reserve":
    print(json.dumps({{"ok": True, "verb": "reserve"}}))
elif verb == "create":
{create_body}
elif verb == "terminate":
    print(json.dumps({{"ok": True, "verb": "terminate", "sandbox_id": "sb-stub"}}))
else:
    print(json.dumps({{"ok": False, "error": "unsupported verb"}}))
    sys.exit(1)
"#
        );
        executable(&path, &script);
        path
    }

    fn sidecar_log(sidecar: &Path) -> Vec<Value> {
        let log = sidecar.with_extension("log");
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).expect("sidecar log json"))
            .collect()
    }

    fn infisical_calls(&self) -> Vec<String> {
        fs::read_to_string(self.path().join("infisical-calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn scenario(&self, scenario: &str) {
        fs::write(self.path().join("scenario"), scenario).unwrap();
    }

    /// Replace the checkout's supervisor script, which is the only artifact
    /// the host can read to classify `seed_role`.
    fn write_start_script(&self, body: &str) {
        fs::write(
            self.path().join("scripts/modal_neura_start.sh"),
            format!("#!/bin/bash\n{body}\n"),
        )
        .unwrap();
    }

    fn cache_dir(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            return self
                .path()
                .join(".test-home/Library/Caches/dev.abhirupghosh.repobox");
        }
        #[cfg(not(target_os = "macos"))]
        self.path().join(".test-xdg/cache/repobox")
    }

    /// Every plaintext bundle still on disk under the hosted cache directory.
    fn orphaned_secret_files(&self) -> Vec<PathBuf> {
        let directory = self.cache_dir().join("hosted/modal");
        let Ok(entries) = fs::read_dir(&directory) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("secrets-"))
            })
            .collect()
    }

    fn repobox(&self, sidecar: &Path) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin!("repobox"));
        command
            .current_dir(self.path())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", self.path().join(".test-home"))
            .env("XDG_CONFIG_HOME", self.path().join(".test-xdg/config"))
            .env("XDG_STATE_HOME", self.path().join(".test-xdg/state"))
            .env("XDG_CACHE_HOME", self.path().join(".test-xdg/cache"))
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            // This suite asserts the boot contract the launcher *composes* —
            // the sandbox environment, the record, the sweep — against a stub
            // sidecar whose tunnels name a host that never answers. The
            // host-side readiness gate would therefore spend its whole
            // cold-boot budget on every launch here. The gate itself is proven
            // end to end in `tests/hosted_lifecycle.rs`.
            .env("REPOBOX_HOSTED_SKIP_READY", "1")
            .env("REPOBOX_MODAL_SIDECAR", sidecar)
            .env_remove("REPOBOX_MODAL_SECRET_BUNDLE_FILE")
            .env_remove("NEURA_MODAL_FRONTEND_ROOT")
            .env_remove("REPOBOX_ENV")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_BRANCH")
            // Determinism: whether `DEV_LOGIN_SECRET` is derived or random is
            // an assertion below, never an accident of the developer's shell.
            .env_remove("REPOBOX_WORKSPACE_MASTER_KEY");
        command
    }

    fn up(&self, sidecar: &Path, extra: &[&str]) -> std::process::Output {
        let mut command = self.repobox(sidecar);
        command
            .args([
                "stack",
                "up",
                "--runtime",
                "modal",
                "--local",
                "postgres",
                "--environment",
                ENVIRONMENT,
                "--detach",
                "--yes",
                "--json",
                "--no-input",
            ])
            .args(extra);
        command.output().expect("run stack up")
    }

    /// `stack up` with a workspace master key the credential store can reach,
    /// which is what lets `DEV_LOGIN_SECRET` be derived instead of randomized.
    fn up_with_master_key(&self, sidecar: &Path) -> std::process::Output {
        let mut command = self.repobox(sidecar);
        command
            .env(
                "REPOBOX_WORKSPACE_MASTER_KEY",
                "master-key-fixture-not-a-credential-32b",
            )
            .args([
                "stack",
                "up",
                "--runtime",
                "modal",
                "--local",
                "postgres",
                "--environment",
                ENVIRONMENT,
                "--detach",
                "--yes",
                "--json",
                "--no-input",
            ]);
        command.output().expect("run stack up")
    }

    fn down(&self, sidecar: &Path) -> std::process::Output {
        let mut command = self.repobox(sidecar);
        command.args([
            "stack",
            "down",
            "--environment",
            ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ]);
        command.output().expect("run stack down")
    }
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn manifest(secrets_block: &str) -> String {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/neura-workspace/repobox.workspace.yml");
    let source = fs::read_to_string(fixture).expect("read the platform workspace fixture");
    let (head, _) = source
        .split_once("\nsecrets:\n")
        .expect("the fixture manifest ends with its secrets block");
    format!("{head}\nsecrets:\n{secrets_block}")
}

/// The manifest the audit cites: `/shared` first, with required keys.
fn ordered_secrets_block() -> &'static str {
    "  source: infisical
  paths:
    backend:
      - path: /shared
        required_keys: [SESSION_COOKIE_PASSWORD, WORKOS_API_KEY, WORKOS_CLIENT_ID]
        allow_overrides: []
      - path: /api
        required_keys: []
        allow_overrides: []
    frontend: /frontend
    tooling: /repobox
  generated_stable: []
  overrides: {}
"
}

/// The platform manifest's real declaration: `DEV_LOGIN_SECRET` is a stable
/// generated secret, so the hosted launch derives it instead of randomizing.
fn stable_dev_login_secrets_block() -> String {
    ordered_secrets_block().replace(
        "  generated_stable: []\n",
        "  generated_stable:\n    - DEV_LOGIN_SECRET\n",
    )
}

fn divergent_secrets_block() -> String {
    format!(
        "{}  bundle_divergence:\n    WORKOS_API_KEY: frontend\n",
        ordered_secrets_block()
    )
}

fn create_ok() -> &'static str {
    r#"    print(json.dumps({"ok": True, "verb": "create", "sandbox_id": "sb-stub",
                      "sandbox_name": request.get("sandbox_name"), "cache_hit": False,
                      "db_mode": request.get("db_mode"), "stack": request.get("stack"),
                      "tunnels": {"8080": "https://gateway.example.modal.host",
                                  "9000": "https://minio.example.modal.host"}}))"#
}

fn create_fails() -> &'static str {
    r#"    print(json.dumps({"ok": False, "error": "modal refused the create"}))
    sys.exit(1)"#
}

fn events(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| line.starts_with('{'))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn event<'a>(events: &'a [Value], name: &str) -> &'a Value {
    events
        .iter()
        .find(|event| event["event"] == name)
        .unwrap_or_else(|| panic!("missing `{name}` event"))
}

fn rendered(output: &std::process::Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_no_secret_values(output: &std::process::Output, sidecar: &Path) {
    let mut haystack = rendered(output);
    for entry in Fixture::sidecar_log(sidecar) {
        haystack.push_str(&entry.to_string());
    }
    for value in SECRET_FIXTURES {
        assert!(!haystack.contains(value), "a secret value reached output");
    }
}

#[test]
fn manifest_declared_paths_reach_the_sandbox_with_the_supervisor_contract() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    assert_eq!(output.status.code(), Some(0), "{}", rendered(&output));

    // The manifest's declared order and its `data.base_environment` drive the
    // fetch — not a hardcoded `preprod:[/api, /frontend]`.
    assert_eq!(
        fixture.infisical_calls(),
        ["preprod /shared", "preprod /api", "preprod /frontend"]
    );

    let events = events(&output.stdout);
    let plan = event(&events, "hosted_secret_plan");
    let expected = [
        "DEV_LOGIN_ENABLED",
        "DEV_LOGIN_SECRET",
        "GITHUB_TOKEN",
        "MINIO_ROOT_PASSWORD",
        "MINIO_ROOT_USER",
        "NPM_TOKEN",
        "NEURA_MODAL_DB",
        "NEURA_SANDBOX_DATA_MODE",
        "NEURA_SANDBOX_STACK",
        "SESSION_COOKIE_PASSWORD",
        "WORKOS_API_KEY",
        "WORKOS_CLIENT_ID",
    ];
    assert_eq!(plan["data"]["injected_names"], serde_json::json!(expected));
    assert_eq!(
        plan["data"]["control_names"],
        serde_json::json!(CONTROL_NAMES)
    );
    assert_eq!(
        plan["data"]["sources"],
        serde_json::json!(["infisical:/shared", "infisical:/api", "infisical:/frontend"])
    );

    let contract = event(&events, "hosted_supervisor_contract");
    assert_eq!(contract["data"]["db_mode"], "postgres");
    assert_eq!(contract["data"]["data_mode"], "seed");
    assert_eq!(contract["data"]["stack"], "full");
    // A launch always says where `DEV_LOGIN_SECRET` came from, never what it
    // is. (Which of the two sources applies is pinned in the tests below; the
    // credential store is process-global, so it is not asserted here.)
    assert!(
        ["workspace_master_key", "per_launch_random"].contains(
            &contract["data"]["dev_login_secret_source"]
                .as_str()
                .unwrap()
        ),
        "the contract event must report a known dev-login secret source"
    );

    // The audit's exact regression: a `/shared` required key reaching the box.
    let create = Fixture::sidecar_log(&sidecar)
        .into_iter()
        .find(|entry| entry["verb"] == "create")
        .expect("create invoked");
    assert_eq!(create["secret_names"], serde_json::json!(expected));
    assert_eq!(create["secret_mode"].as_u64(), Some(0o600));
    // The deny list and non-allowlisted names never make the crossing.
    let injected = create["secret_names"].to_string();
    assert!(!injected.contains("MODAL_TOKEN_ID"));
    assert!(!injected.contains("UNRELATED_NAME"));

    assert!(
        fixture.orphaned_secret_files().is_empty(),
        "a successful launch must leave no plaintext bundle behind"
    );
    assert_no_secret_values(&output, &sidecar);
}

#[test]
fn a_missing_required_key_fails_closed_before_any_sandbox_exists() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("missing_required");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    // `secret_bundle_failed` is a runtime refusal (exit 1), not a usage error.
    assert_eq!(output.status.code(), Some(1), "{}", rendered(&output));
    let error: Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stderr).trim()).expect("error json");
    assert_eq!(error["error"]["code"], "secret_bundle_failed");
    assert!(
        error["error"]["message"]
            .as_str()
            .expect("message")
            .contains("SESSION_COOKIE_PASSWORD")
    );
    // Fail-closed means the vault walk stops and the sidecar is never reached.
    assert_eq!(fixture.infisical_calls(), ["preprod /shared"]);
    assert!(Fixture::sidecar_log(&sidecar).is_empty());
    assert!(fixture.orphaned_secret_files().is_empty());
    assert_no_secret_values(&output, &sidecar);
}

#[test]
fn an_undeclared_frontend_divergence_fails_closed() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("divergent");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    // `secret_bundle_failed` is a runtime refusal (exit 1), not a usage error.
    assert_eq!(output.status.code(), Some(1), "{}", rendered(&output));
    let error: Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stderr).trim()).expect("error json");
    assert_eq!(error["error"]["code"], "secret_bundle_failed");
    assert!(
        error["error"]["message"]
            .as_str()
            .expect("message")
            .contains("WORKOS_API_KEY")
    );
    assert!(Fixture::sidecar_log(&sidecar).is_empty());
    assert!(fixture.orphaned_secret_files().is_empty());
    assert_no_secret_values(&output, &sidecar);
}

#[test]
fn a_declared_divergence_routes_the_frontend_copy_into_the_single_sandbox_env() {
    let fixture = Fixture::new(&divergent_secrets_block());
    fixture.scenario("divergent");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    assert_eq!(output.status.code(), Some(0), "{}", rendered(&output));
    let events = events(&output.stdout);
    assert_eq!(
        event(&events, "hosted_secret_plan")["data"]["bundle_divergence_frontend_names"],
        serde_json::json!(["WORKOS_API_KEY"])
    );
    assert!(
        event(&events, "hosted_secret_plan")["data"]["injected_names"]
            .as_array()
            .expect("injected names")
            .contains(&Value::String("WORKOS_API_KEY".to_owned()))
    );
    assert_no_secret_values(&output, &sidecar);
}

#[test]
fn a_failed_create_removes_the_plaintext_bundle() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    let sidecar = fixture.write_sidecar("sidecar-create-fails", create_fails());
    let output = fixture.up(&sidecar, &[]);
    assert_ne!(output.status.code(), Some(0), "{}", rendered(&output));
    // The bundle existed for the invocation and is gone once it returned.
    let create = Fixture::sidecar_log(&sidecar)
        .into_iter()
        .find(|entry| entry["verb"] == "create")
        .expect("create invoked");
    assert_eq!(create["secret_file_present"], Value::Bool(true));
    assert!(
        fixture.orphaned_secret_files().is_empty(),
        "a failed create must not orphan a plaintext bundle"
    );
    assert_no_secret_values(&output, &sidecar);
}

#[test]
fn a_refused_npmrc_never_writes_a_plaintext_bundle() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    fs::write(
        fixture.path().join(".npmrc"),
        "//npm.pkg.github.com/:_authToken=literal-fixture-not-a-credential\n",
    )
    .unwrap();
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    assert_eq!(output.status.code(), Some(2), "{}", rendered(&output));
    let error: Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stderr).trim()).expect("error json");
    assert_eq!(error["error"]["code"], "hosted_npmrc_literal_credential");
    // A refusal this cheap must come *before* the secret store is touched: a
    // launch that cannot proceed has no business pulling three declared paths
    // out of the vault first.
    assert!(
        fixture.infisical_calls().is_empty(),
        "a refused launch must not read a single declared secret path"
    );
    // The scan runs before the lock and long before any bundle is written.
    assert!(Fixture::sidecar_log(&sidecar).is_empty());
    assert!(fixture.orphaned_secret_files().is_empty());
    assert_no_secret_values(&output, &sidecar);
}

#[test]
fn a_missing_start_script_refuses_before_the_secret_store_is_touched() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    fs::remove_file(fixture.path().join("scripts/modal_neura_start.sh")).unwrap();
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    assert_eq!(output.status.code(), Some(2), "{}", rendered(&output));
    let error: Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stderr).trim()).expect("error json");
    assert_eq!(error["error"]["code"], "hosted_start_script_missing");
    assert!(
        fixture.infisical_calls().is_empty(),
        "a refused launch must not read a single declared secret path"
    );
    assert!(Fixture::sidecar_log(&sidecar).is_empty());
}

#[test]
fn the_dry_run_preview_carries_the_supervisor_contract_before_a_sandbox_is_billed() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &["--dry-run"]);
    assert_eq!(output.status.code(), Some(0), "{}", rendered(&output));

    let events = events(&output.stdout);
    let warnings = event(&events, "plan")["data"]["warnings"]
        .as_array()
        .expect("plan warnings")
        .iter()
        .filter_map(|warning| warning["code"].as_str())
        .collect::<Vec<_>>();
    // The fixture's supervisor script says nothing about the seed role, so
    // the host cannot classify it and must not warn: in-sandbox Postgres is
    // every hosted plan, and warning on it warned on the one consumer whose
    // supervisor mints the role (#261). The `superuser` case is covered below.
    assert!(
        !warnings.contains(&"hosted_seed_mode_superuser_role"),
        "a checkout that gives no evidence of a bypass role must not be warned about: {warnings:?}"
    );
    // The same axes the launch would inject, previewed without spending.
    let contract = event(&events, "hosted_supervisor_contract");
    assert_eq!(contract["data"]["db_mode"], "postgres");
    assert_eq!(contract["data"]["data_mode"], "seed");
    assert_eq!(contract["data"]["stack"], "full");
    assert_eq!(
        contract["data"]["seed_role"], "unknown",
        "a script that names neither marker is unknown, which is a report and not a verdict"
    );
    assert!(
        contract["data"].get("dev_login_secret_source").is_none(),
        "no credential is derived at preview time, so no source is claimed"
    );
    // A preview reads nothing and creates nothing.
    assert!(fixture.infisical_calls().is_empty());
    assert!(Fixture::sidecar_log(&sidecar).is_empty());
    assert!(fixture.orphaned_secret_files().is_empty());
}

/// The three `seed_role` readings, on the preview, where no sandbox is billed.
///
/// Each case is the checkout's supervisor script and nothing else: the host
/// cannot run the supervisor, so the script is the whole of its evidence.
#[test]
fn the_preview_classifies_the_seed_role_from_the_checkouts_supervisor_script() {
    for (script, expected_role, expect_warning) in [
        // Neura#842's shape: the role the API's guard requires.
        (
            "psql -c \"CREATE ROLE neura_app LOGIN NOBYPASSRLS\"",
            "minted",
            false,
        ),
        // The phase stamp the golden-dogfood gate reads back out of phases.tsv
        // is equally good evidence, and is what a script that mints the role
        // through a helper still writes.
        ("phase seed_role_verified", "minted", false),
        // Positive evidence of the composition the API refuses.
        (
            "psql -c \"ALTER ROLE neura_app BYPASSRLS\"",
            "superuser",
            true,
        ),
        // Says nothing either way. Not a verdict, and not a warning.
        ("echo starting", "unknown", false),
    ] {
        let fixture = Fixture::new(ordered_secrets_block());
        fixture.scenario("success");
        fixture.write_start_script(script);
        let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
        let output = fixture.up(&sidecar, &["--dry-run"]);
        assert_eq!(output.status.code(), Some(0), "{}", rendered(&output));

        let events = events(&output.stdout);
        let contract = event(&events, "hosted_supervisor_contract");
        assert_eq!(
            contract["data"]["seed_role"], expected_role,
            "script `{script}` must classify as {expected_role}"
        );
        let warnings = event(&events, "plan")["data"]["warnings"]
            .as_array()
            .expect("plan warnings")
            .iter()
            .filter_map(|warning| warning["code"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            warnings.contains(&"hosted_seed_mode_superuser_role"),
            expect_warning,
            "script `{script}` warning expectation: {warnings:?}"
        );
    }
}

/// A checkout that asks for the bypass role is warned about on the launch
/// plan too, not only on the preview — an agent that skipped `--dry-run` must
/// still be told before the sandbox it is billing tries to boot.
#[test]
fn a_bypass_role_checkout_warns_on_the_launch_plan_as_well_as_the_preview() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    fixture.write_start_script("psql -c \"ALTER ROLE neura_app BYPASSRLS\"");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);

    let events = events(&output.stdout);
    let warnings = event(&events, "plan")["data"]["warnings"]
        .as_array()
        .expect("plan warnings")
        .iter()
        .filter_map(|warning| warning["code"].as_str())
        .collect::<Vec<_>>();
    assert!(
        warnings.contains(&"hosted_seed_mode_superuser_role"),
        "the launch plan must carry the warning too: {warnings:?}"
    );
    assert_eq!(
        event(&events, "hosted_supervisor_contract")["data"]["seed_role"],
        "superuser"
    );
}

#[test]
fn a_declared_divergence_warns_that_one_sandbox_cannot_split_it() {
    let fixture = Fixture::new(&divergent_secrets_block());
    fixture.scenario("divergent");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    assert_eq!(output.status.code(), Some(0), "{}", rendered(&output));
    let events = events(&output.stdout);
    let warning = event(&events, "plan")["data"]["warnings"]
        .as_array()
        .expect("plan warnings")
        .iter()
        .find(|warning| warning["code"] == "hosted_bundle_divergence_collapsed")
        .cloned()
        .expect("a collapsed divergence must be reported");
    let message = warning["message"].as_str().expect("warning message");
    assert!(message.contains("WORKOS_API_KEY"), "{message}");
    assert!(message.contains("frontend"), "{message}");
    assert_no_secret_values(&output, &sidecar);
}

#[test]
fn a_derived_dev_login_secret_is_stable_across_launches() {
    let fixture = Fixture::new(&stable_dev_login_secrets_block());
    fixture.scenario("success");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());

    let first = fixture.up_with_master_key(&sidecar);
    assert_eq!(first.status.code(), Some(0), "{}", rendered(&first));
    let source = event(&events(&first.stdout), "hosted_supervisor_contract")["data"]
        ["dev_login_secret_source"]
        .as_str()
        .expect("dev login secret source")
        .to_owned();
    assert_eq!(source, "workspace_master_key");
    // The plan says `generated_stable`, the word the local stack uses for the
    // same derivation — not `generated`, which would imply it dies with the
    // sandbox. Still `secret: true`, still no value.
    let row = event(&events(&first.stdout), "plan")["data"]["environment_variables"]
        .as_array()
        .expect("environment_variables")
        .iter()
        .find(|row| row["name"] == "DEV_LOGIN_SECRET")
        .cloned()
        .expect("DEV_LOGIN_SECRET is planned");
    assert_eq!(row["source"], "generated_stable");
    assert_eq!(row["secret"], Value::Bool(true));
    assert!(row.get("value").is_none());

    let teardown = fixture.down(&sidecar);
    assert_eq!(teardown.status.code(), Some(0), "{}", rendered(&teardown));
    let second = fixture.up_with_master_key(&sidecar);
    assert_eq!(second.status.code(), Some(0), "{}", rendered(&second));

    // Digests, never values: a per-launch random secret would differ here, and
    // a later `stack url` could never rebuild a dev-login URL from it.
    let digests = Fixture::sidecar_log(&sidecar)
        .into_iter()
        .filter(|entry| entry["verb"] == "create")
        .map(|entry| entry["dev_login_digest"].clone())
        .collect::<Vec<_>>();
    assert_eq!(digests.len(), 2, "two launches must both inject the secret");
    assert!(!digests[0].is_null());
    assert_eq!(
        digests[0], digests[1],
        "a derived dev-login secret must be recomputable, not per launch"
    );
    assert_no_secret_values(&second, &sidecar);
}

#[test]
fn stack_down_sweeps_a_bundle_stranded_by_a_killed_launch() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let up = fixture.up(&sidecar, &[]);
    assert_eq!(up.status.code(), Some(0), "{}", rendered(&up));

    // What a `SIGKILL` between the write and the sidecar's unlink leaves.
    let orphan = fixture
        .cache_dir()
        .join("hosted/modal/secrets-00000000-0000-4000-8000-000000000000.json");
    fs::write(&orphan, r#"{"NPM_TOKEN":"orphaned-fixture"}"#).unwrap();
    let stale = std::time::SystemTime::now() - std::time::Duration::from_mins(30);
    fs::File::options()
        .write(true)
        .open(&orphan)
        .unwrap()
        .set_modified(stale)
        .unwrap();

    let down = fixture.down(&sidecar);
    assert_eq!(down.status.code(), Some(0), "{}", rendered(&down));
    assert!(
        !orphan.exists(),
        "tearing the stack down must leave no plaintext bundle behind"
    );
}

#[test]
fn a_held_checkout_lock_refuses_before_a_plaintext_bundle_is_written() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let first = fixture.up(&sidecar, &[]);
    assert_eq!(first.status.code(), Some(0), "{}", rendered(&first));
    let before = fixture.orphaned_secret_files();
    assert!(before.is_empty());

    let second = fixture.up(&sidecar, &[]);
    assert_eq!(second.status.code(), Some(2), "{}", rendered(&second));
    let error: Value =
        serde_json::from_str(String::from_utf8_lossy(&second.stderr).trim()).expect("error json");
    assert_eq!(error["error"]["code"], "hosted_checkout_lock_held");
    assert!(
        fixture.orphaned_secret_files().is_empty(),
        "a lock refusal must not orphan a plaintext bundle"
    );
}

#[test]
fn a_stale_bundle_from_a_killed_launch_is_swept_by_the_next_one() {
    let fixture = Fixture::new(ordered_secrets_block());
    fixture.scenario("success");
    let directory = fixture.cache_dir().join("hosted/modal");
    fs::create_dir_all(&directory).unwrap();
    let orphan = directory.join("secrets-00000000-0000-4000-8000-000000000000.json");
    fs::write(&orphan, r#"{"NPM_TOKEN":"orphaned-fixture"}"#).unwrap();
    let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_hours(2);
    fs::File::options()
        .write(true)
        .open(&orphan)
        .unwrap()
        .set_modified(two_hours_ago)
        .unwrap();

    let sidecar = fixture.write_sidecar("sidecar-ok", create_ok());
    let output = fixture.up(&sidecar, &[]);
    assert_eq!(output.status.code(), Some(0), "{}", rendered(&output));
    assert!(
        !orphan.exists(),
        "the next launch must reap an orphaned plaintext bundle"
    );
    assert!(fixture.orphaned_secret_files().is_empty());
}
