#![cfg(unix)]

//! End-to-end hosted Modal behaviour through the real dispatcher, driven by a
//! stub sidecar over the `REPOBOX_MODAL_SIDECAR` seam.
//!
//! Every assertion here is a defect the 2026-08-30 audit reproduced against a
//! live, billed sandbox:
//!
//! - `stack up --hosted modal` exited 0 for a sandbox whose entrypoint had
//!   already died (11 host probes, all `000`).
//! - `runtime` stayed `{sandbox_id: null, gateway_url: null, ...}` and
//!   `bindings[].url` kept advertising `http://127.0.0.1:8000`.
//! - `stack status`, `stack url`, `stack logs`, and `stack restart` all
//!   answered `stack_not_running` with a suggestion that loops an agent into
//!   `hosted_checkout_lock_held`; bare `stack list` said `running: false`.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use repobox_core::paths::RepoboxPaths;
use repobox_runtime_modal::{HostedRecord, record_path, write_hosted_record};
use serde_json::Value;
use uuid::Uuid;

const ENVIRONMENT: &str = "feature/hosted-obs";
const WORKSPACE_ID: &str = "0a6d2cb9-23ea-4b7f-a74f-70855a32e681";
/// Reserved discard port: every connection is refused instantly, which is the
/// `000` transport class the ADR requires the gate to treat as not-ready.
const DEAD_GATEWAY: &str = "https://127.0.0.1:9";
const DEAD_MINIO: &str = "https://127.0.0.1:9/minio";

const MANIFEST: &str = r#"version: 1
workspace:
  id: 0a6d2cb9-23ea-4b7f-a74f-70855a32e681
  name: hosted-obs
members:
  - { name: backend, repo: abhirupghosh/hosted-obs, path: ., git: { base_branch: main } }
data:
  base_environment: preprod
bindings:
  api:
    member: backend
    role: http
    shared: { url: https://api.preprod.abhirupghosh.com, health: /health }
    local: { exec: [sh, -c, "exit 0"], url: "http://127.0.0.1:8000", health: /health }
    consumes: [postgres]
  web:
    member: backend
    role: http
    shared: { url: https://app.preprod.abhirupghosh.com, health: /api/health }
    local: { exec: [sh, -c, "exit 0"], url: "http://127.0.0.1:3517", health: /api/health }
    consumes: [api]
state:
  postgres:
    default_mode: local
    local: { image: "pgvector/pgvector:pg18", host_port: 16432, container_port: 5432, command: [postgres] }
    env: { DATABASE_URL: pooled }
  blob:
    default_mode: "off"
    "off": { tier_override: { storage: platform } }
    local: { image: "cgr.dev/chainguard/minio:latest", host_port: 16900, container_port: 9000, command: [server, /data] }
    env: { S3_ENDPOINT_URL: endpoint }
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
        let directory = tempfile::tempdir().expect("hosted fixture");
        let root = directory.path();
        // `stack url` derives its environment from the checkout's branch, so
        // the fixture needs a real (empty) repository on that branch.
        let init = std::process::Command::new("git")
            .current_dir(root)
            .args(["init", "-q", "-b", ENVIRONMENT, "."])
            .status()
            .expect("git init");
        assert!(init.success(), "git init failed for the hosted fixture");
        fs::write(root.join("repobox.workspace.yml"), MANIFEST).unwrap();
        // The certified supervisor entrypoint must exist or the launch is
        // refused with `hosted_start_script_missing` before anything else.
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/modal_neura_start.sh"),
            "#!/usr/bin/env bash\nexit 0\n",
        )
        .unwrap();
        fs::write(
            root.join("secret-bundle.json"),
            r#"{"WORKOS_API_KEY":"fixture-not-a-real-value"}"#,
        )
        .unwrap();
        Self { directory }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    /// A stub `REPOBOX_MODAL_SIDECAR` that answers the three shipped verbs
    /// with the exact JSON the real Python sidecar emits.
    fn sidecar(&self, gateway: &str, minio: &str) -> PathBuf {
        let path = self.path().join("stub-sidecar");
        fs::write(
            &path,
            format!(
                r#"#!/bin/sh
cat >/dev/null
case "$1" in
  reserve) printf '{{"ok":true,"verb":"reserve"}}\n' ;;
  create) printf '{{"ok":true,"verb":"create","sandbox_id":"sb-stub-obs","sandbox_name":"rbx-stub-obs","cache_hit":false,"db_mode":"postgres","stack":"full","tunnels":{{"8080":"{gateway}","9000":"{minio}"}}}}\n' ;;
  terminate) printf '{{"ok":true,"verb":"terminate","sandbox_id":"sb-stub-obs"}}\n' ;;
  *) printf '{{"ok":false,"error":"unsupported stub verb"}}\n'; exit 1 ;;
esac
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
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

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("repobox").expect("repobox binary");
        command
            .current_dir(self.path())
            .env("HOME", self.path().join(".test-home"))
            .env("XDG_CONFIG_HOME", self.path().join(".test-xdg/config"))
            .env("XDG_STATE_HOME", self.path().join(".test-xdg/state"))
            .env("XDG_CACHE_HOME", self.path().join(".test-xdg/cache"))
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            .env("NEURA_MODAL_FRONTEND_ROOT", self.path())
            .env(
                "REPOBOX_MODAL_SECRET_BUNDLE_FILE",
                self.path().join("secret-bundle.json"),
            )
            .env_remove("REPOBOX_ENV")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_SHARED")
            .env_remove("REPOBOX_BRANCH")
            .env_remove("REPOBOX_OFF");
        command
    }

    /// Launch through the stub sidecar. `detach` chooses whether the readiness
    /// gate runs at all.
    fn launch(&self, gateway: &str, minio: &str, detach: bool) -> std::process::Output {
        let sidecar = self.sidecar(gateway, minio);
        let mut command = self.command();
        command
            .env("REPOBOX_MODAL_SIDECAR", sidecar)
            // A budget the test can afford; the shipped default is the ADR's
            // 45-minute cold-boot budget.
            .env("REPOBOX_HOSTED_READY_TIMEOUT_SECONDS", "1")
            .env("REPOBOX_HOSTED_READY_INTERVAL_MILLIS", "50")
            .args(["stack", "up", "--hosted", "modal", "--local", "postgres"]);
        if detach {
            command.arg("--detach");
        }
        command
            .args(["--yes", "--json", "--no-input"])
            .output()
            .expect("run hosted stack up")
    }

    /// Write a hosted record straight to XDG state, standing in for a launch
    /// this process did not perform.
    fn seed_record(&self, gateway: Option<&str>, minio: Option<&str>) -> HostedRecord {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let mut record = HostedRecord::reservation("rbx-seeded", workspace_id, ENVIRONMENT);
        record.sandbox_id = Some("sb-seeded".to_owned());
        if let Some(gateway) = gateway {
            record.tunnels.insert("8080".to_owned(), gateway.to_owned());
        }
        if let Some(minio) = minio {
            record.tunnels.insert("9000".to_owned(), minio.to_owned());
        }
        let path = record_path(&self.paths(), workspace_id, ENVIRONMENT, "seeded-launch");
        write_hosted_record(&path, &record).expect("seed hosted record");
        record
    }

    fn hosted_record_count(&self) -> usize {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let directory = record_path(&self.paths(), workspace_id, ENVIRONMENT, "x")
            .parent()
            .unwrap()
            .to_path_buf();
        fs::read_dir(directory).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .count()
        })
    }
}

/// Parse every JSON value on stdout. Streamed events are one per line, but the
/// final `stack down` receipt is pretty-printed across several, so this reads
/// concatenated values rather than assuming one per line.
fn stream(output: &std::process::Output) -> Vec<Value> {
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .map(|value| value.expect("JSON stdout value"))
        .collect()
}

fn events<'a>(stream: &'a [Value], name: &str) -> Vec<&'a Value> {
    stream
        .iter()
        .filter(|envelope| envelope["event"] == name)
        .map(|envelope| &envelope["data"])
        .collect()
}

fn error_envelope(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stderr).expect("JSON error envelope on stderr")
}

fn json_data(output: &std::process::Output) -> Value {
    let value: Value = serde_json::from_slice(&output.stdout).expect("JSON success envelope");
    value["data"].clone()
}

#[test]
fn a_hosted_launch_whose_gateway_never_answers_fails_closed_and_keeps_the_record() {
    let fixture = Fixture::new();
    let output = fixture.launch(DEAD_GATEWAY, DEAD_MINIO, false);

    assert!(
        !output.status.success(),
        "a launch must never report success for a gateway that never served"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "hosted_not_ready_timeout is a runtime failure"
    );
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_not_ready_timeout");
    assert_eq!(error["error"]["kind"], "runtime");
    let suggestion = error["error"]["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("repobox stack down"),
        "the sandbox is still up, so teardown must be named: {suggestion}"
    );
    assert!(
        !suggestion.contains("repobox stack up"),
        "the suggestion must not loop into a duplicate launch: {suggestion}"
    );

    let stream = stream(&output);
    let not_ready = events(&stream, "hosted_not_ready");
    assert!(
        !not_ready.is_empty(),
        "every not-ready probe must be observable"
    );
    assert_eq!(not_ready[0]["path"], "/api-health");
    assert_eq!(not_ready[0]["http_class"], "000");
    assert!(events(&stream, "hosted_ready").is_empty());
    assert!(
        stream.iter().all(|envelope| envelope["event"] != "result"),
        "a failed readiness gate must not emit a success result"
    );
    // The record survives so `stack down` can still terminate the sandbox.
    assert_eq!(fixture.hosted_record_count(), 1);

    // And the read surfaces can see it, which is how an operator recovers.
    let list = fixture
        .command()
        .args(["stack", "list", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(list.status.success());
    assert_eq!(json_data(&list)["running"], true);

    // The error's own suggestion promises `stack down` works from here.
    let sidecar = fixture.sidecar(DEAD_GATEWAY, DEAD_MINIO);
    let down = fixture
        .command()
        .env("REPOBOX_MODAL_SIDECAR", sidecar)
        .args(["stack", "down", "--yes", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        down.status.success(),
        "down must clean up after a failed readiness gate: {}",
        String::from_utf8_lossy(&down.stderr)
    );
    assert_eq!(fixture.hosted_record_count(), 0);
}

#[test]
fn detach_skips_the_gate_and_reports_readiness_not_checked_with_a_real_gateway() {
    let fixture = Fixture::new();
    let output = fixture.launch(
        "https://gateway.example.modal.host",
        "https://minio.example.modal.host",
        true,
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stream = stream(&output);
    assert!(
        events(&stream, "hosted_not_ready").is_empty(),
        "--detach must not probe"
    );
    assert!(events(&stream, "hosted_ready").is_empty());

    let result = events(&stream, "result");
    assert_eq!(result.len(), 1, "one result event per launch");
    // `MutationReceipt.resource` is `#[serde(flatten)]`, so the plan's own keys
    // sit at the top of the event data.
    let runtime = &result[0]["runtime"];
    assert_eq!(
        runtime["readiness"], "not_checked",
        "a detached launch proved nothing and must say so"
    );
    assert_eq!(runtime["driver"], "modal");
    assert_eq!(runtime["location"], "sandbox");
    assert_eq!(runtime["sandbox_id"], "sb-stub-obs");
    assert_eq!(runtime["sandbox_name"], "rbx-stub-obs");
    assert_eq!(runtime["gateway_url"], "https://gateway.example.modal.host");
    assert_eq!(runtime["minio_url"], "https://minio.example.modal.host");

    let bindings = result[0]["bindings"].as_array().unwrap();
    let url_of = |name: &str| {
        bindings
            .iter()
            .find(|binding| binding["name"] == name)
            .map(|binding| binding["url"].clone())
            .unwrap()
    };
    assert_eq!(url_of("web"), "https://gateway.example.modal.host/");
    assert_eq!(
        url_of("api"),
        "https://gateway.example.modal.host/api-backend/"
    );
    let serialized = serde_json::to_string(&stream).unwrap();
    assert!(
        !serialized.contains("127.0.0.1"),
        "a hosted envelope must never advertise host loopback"
    );
    assert!(
        !serialized.contains("preprod.abhirupghosh.com"),
        "a hosted envelope must never advertise live preprod"
    );
}

#[test]
fn down_terminates_the_stub_sandbox_and_clears_the_record() {
    let fixture = Fixture::new();
    let up = fixture.launch(
        "https://gateway.example.modal.host",
        "https://minio.example.modal.host",
        true,
    );
    assert!(up.status.success());
    assert_eq!(fixture.hosted_record_count(), 1);

    let sidecar = fixture.sidecar(
        "https://gateway.example.modal.host",
        "https://minio.example.modal.host",
    );
    let down = fixture
        .command()
        .env("REPOBOX_MODAL_SIDECAR", sidecar)
        .args(["stack", "down", "--yes", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        down.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&down.stderr)
    );
    let stream = stream(&down);
    assert_eq!(events(&stream, "hosted_record_deleted").len(), 1);
    assert_eq!(events(&stream, "hosted_checkout_lock")[0]["held"], false);
    assert_eq!(fixture.hosted_record_count(), 0);
}

#[test]
fn status_reports_the_hosted_sandbox_with_a_probe_derived_health_state() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("REPOBOX_HOSTED_READY_TIMEOUT_SECONDS", "1")
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "a recorded hosted sandbox is not stack_not_running: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = json_data(&output);
    assert_eq!(data["runtime"]["sandbox_id"], "sb-seeded");
    assert_eq!(data["runtime"]["gateway_url"], DEAD_GATEWAY);
    assert_eq!(
        data["runtime"]["readiness"], "not_ready",
        "a refused gateway is not_ready, never ready"
    );
    let api = data["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "api")
        .expect("api row");
    assert_eq!(
        api["health_state"], "starting",
        "a hosted stack that has never served a 200 is starting"
    );
    assert!(
        api["pid"].is_null(),
        "there is no host child for a hosted row"
    );
    assert_eq!(api["detail"], "in-sandbox process");
    assert_eq!(api["url"], "https://127.0.0.1:9/api-backend/");
    assert_eq!(data["instances"][0]["driver"], "modal");
    assert_eq!(data["instances"][0]["services"][0]["state"], "not_ready");
}

#[test]
fn status_names_the_database_the_launch_baked_not_the_manifest_default() {
    let fixture = Fixture::new();
    // A manifest whose postgres defaults to shared preprod, which
    // `--hosted modal` refuses outright — so status must never report it.
    fs::write(
        fixture.path().join("repobox.workspace.yml"),
        MANIFEST.replace(
            "  postgres:\n    default_mode: local",
            "  postgres:\n    default_mode: shared\n    shared: { provider: xata, database: platform, branch: preprod, role: readonly }",
        ),
    )
    .unwrap();
    let up = fixture.launch(
        "https://gateway.example.modal.host",
        "https://minio.example.modal.host",
        true,
    );
    assert!(
        up.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&up.stderr)
    );

    let output = fixture
        .command()
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = json_data(&output);
    let postgres = data["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "postgres")
        .expect("postgres row");
    assert_eq!(
        postgres["mode"], "local",
        "the sandbox baked its own Postgres; reporting `shared` would name preprod"
    );
    assert_eq!(postgres["mode_source"], "guard");
}

#[test]
fn status_reports_unknown_readiness_when_no_gateway_tunnel_exists() {
    let fixture = Fixture::new();
    fixture.seed_record(None, None);

    let output = fixture
        .command()
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let data = json_data(&output);
    assert_eq!(
        data["runtime"]["readiness"], "unknown",
        "no gateway to probe is unknown, never not_ready and never ready"
    );
    assert!(data["runtime"]["gateway_url"].is_null());
    let api = data["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "api")
        .expect("api row");
    assert_eq!(api["health_state"], "unknown");
}

#[test]
fn url_returns_the_gateway_and_the_certified_tunnel_map() {
    let fixture = Fixture::new();
    fixture.seed_record(
        Some("https://gateway.example.modal.host"),
        Some("https://minio.example.modal.host"),
    );

    let output = fixture
        .command()
        .args(["stack", "url", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = json_data(&output);
    assert_eq!(data["environment"], ENVIRONMENT);
    assert_eq!(data["gateway"], "https://gateway.example.modal.host");
    assert_eq!(
        data["tunnels"]["8080"],
        "https://gateway.example.modal.host"
    );
    assert_eq!(data["tunnels"]["9000"], "https://minio.example.modal.host");
    assert_eq!(data["urls"]["web"], "https://gateway.example.modal.host/");
    assert_eq!(
        data["urls"]["api"],
        "https://gateway.example.modal.host/api-backend/"
    );
    assert_eq!(
        data["urls"]["health"],
        "https://gateway.example.modal.host/api-health"
    );
    assert_eq!(data["urls"]["minio"], "https://minio.example.modal.host");
    assert_eq!(data["runtime"]["sandbox_id"], "sb-seeded");
    assert!(
        !output.stdout.starts_with(b"dev_login"),
        "dev_login_url is never emitted"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("dev_login"));

    let filtered = fixture
        .command()
        .args(["stack", "url", "api", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(filtered.status.success());
    let filtered = json_data(&filtered);
    assert_eq!(
        filtered["urls"],
        serde_json::json!({"api": "https://gateway.example.modal.host/api-backend/"})
    );
}

#[test]
fn bare_list_reports_a_hosted_sandbox_as_running_without_probing() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .args(["stack", "list", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let data = json_data(&output);
    assert_eq!(data["workspace"], "hosted-obs");
    assert_eq!(data["environment"], ENVIRONMENT);
    assert_eq!(data["running"], true);
    assert_eq!(data["runtime"]["driver"], "modal");
    assert_eq!(data["runtime"]["sandbox_id"], "sb-seeded");
    assert_eq!(data["runtime"]["gateway_url"], DEAD_GATEWAY);
    assert_eq!(
        data["runtime"]["readiness"], "not_checked",
        "list is a local read and must not claim a live observation"
    );
}

#[test]
fn logs_and_restart_refuse_honestly_instead_of_denying_the_sandbox_exists() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    for argv in [
        vec!["stack", "logs", "--json", "--no-input"],
        vec!["stack", "restart", "api", "--json", "--no-input"],
    ] {
        let output = fixture.command().args(&argv).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{argv:?} must be a usage refusal, not a not-found"
        );
        let error = error_envelope(&output);
        assert_eq!(
            error["error"]["code"], "hosted_operation_unsupported",
            "{argv:?} must not answer stack_not_running while a hosted record exists"
        );
        let suggestion = error["error"]["suggestion"].as_str().unwrap();
        assert!(
            !suggestion.contains("repobox stack up"),
            "{argv:?} suggestion loops into hosted_checkout_lock_held: {suggestion}"
        );
        assert!(suggestion.contains("Wave 2"), "{argv:?}: {suggestion}");
    }
}
