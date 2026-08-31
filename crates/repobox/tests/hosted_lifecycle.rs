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
        let fixture = Self { directory };
        // Every surface that can reach the control plane needs a sidecar, and
        // `stack status` now polls liveness whenever its HTTP probe does not
        // prove the gateway is serving. Without a stub on `PATH` that call
        // would try to spawn the real `uv run --with modal`.
        fixture.sidecar(DEAD_GATEWAY, DEAD_MINIO);
        fixture
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn sidecar_path(&self) -> PathBuf {
        self.path().join("stub-sidecar")
    }

    /// A stub `REPOBOX_MODAL_SIDECAR` that answers the shipped verbs with the
    /// exact JSON the real Python sidecar emits.
    ///
    /// `poll` is scripted from the environment so one stub can stand in for a
    /// live sandbox and for the audit's corpse without a second script.
    fn sidecar(&self, gateway: &str, minio: &str) -> PathBuf {
        let path = self.sidecar_path();
        fs::write(
            &path,
            format!(
                r#"#!/bin/sh
cat >/dev/null
case "$1" in
  reserve) printf '{{"ok":true,"verb":"reserve"}}\n' ;;
  create) printf '{{"ok":true,"verb":"create","sandbox_id":"sb-stub-obs","sandbox_name":"rbx-stub-obs","cache_hit":false,"db_mode":"postgres","stack":"full","tunnels":{{"8080":"{gateway}","9000":"{minio}"}}}}\n' ;;
  poll) printf '{{"ok":true,"verb":"poll","sandbox_id":"sb-stub-obs","running":%s,"returncode":%s}}\n' "${{STUB_SANDBOX_RUNNING:-true}}" "${{STUB_SANDBOX_RETURNCODE:-null}}" ;;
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
            .env("REPOBOX_MODAL_SIDECAR", self.sidecar_path())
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

    /// Launch through the stub sidecar with the shipped readiness gate armed.
    fn launch(&self, gateway: &str, minio: &str) -> std::process::Output {
        self.launch_with(gateway, minio, &[], false, &[])
    }

    /// The audit's own live repro argv, which passes `--detach`. Under
    /// `--hosted modal` that flag is a no-op: the gate still runs.
    fn launch_detached(&self, gateway: &str, minio: &str) -> std::process::Output {
        self.launch_with(gateway, minio, &["--detach"], false, &[])
    }

    /// Opt out of the gate the only way the product allows: an environment
    /// variable nobody passes by habit. There is no flag for this.
    fn launch_without_gate(&self, gateway: &str, minio: &str) -> std::process::Output {
        self.launch_with(gateway, minio, &[], true, &[])
    }

    /// The audit's live P0, reproduced exactly: the tunnels are allocated and
    /// the entrypoint is already dead.
    fn launch_dead_sandbox(&self) -> std::process::Output {
        self.launch_with(
            DEAD_GATEWAY,
            DEAD_MINIO,
            &[],
            false,
            &[
                ("STUB_SANDBOX_RUNNING", "false"),
                ("STUB_SANDBOX_RETURNCODE", "1"),
            ],
        )
    }

    fn launch_with(
        &self,
        gateway: &str,
        minio: &str,
        extra: &[&str],
        skip_gate: bool,
        envs: &[(&str, &str)],
    ) -> std::process::Output {
        let sidecar = self.sidecar(gateway, minio);
        let mut command = self.command();
        command
            .env("REPOBOX_MODAL_SIDECAR", sidecar)
            // A budget the test can afford; the shipped default is the ADR's
            // 45-minute cold-boot budget.
            .env("REPOBOX_HOSTED_READY_TIMEOUT_SECONDS", "1")
            .env("REPOBOX_HOSTED_READY_INTERVAL_MILLIS", "50")
            .args(["stack", "up", "--hosted", "modal", "--local", "postgres"])
            .args(extra);
        for (name, value) in envs {
            command.env(name, value);
        }
        if skip_gate {
            command.env("REPOBOX_HOSTED_SKIP_READY", "1");
        }
        command
            .args(["--yes", "--json", "--no-input"])
            .output()
            .expect("run hosted stack up")
    }

    /// Write a hosted record straight to XDG state, standing in for a launch
    /// this process did not perform.
    ///
    /// Deliberately leaves `db_mode` and `ready_at` unset: that is the shape
    /// every record written by 0.2.0 has, and the shape the read surfaces have
    /// to stay honest about.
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

    /// A record that never became a sandbox: `create` failed after the
    /// reservation was written, so `sandbox_id` is null and no tunnel exists.
    /// Nothing reaps these yet, so one can sit in XDG state indefinitely.
    fn seed_reservation_record(&self) {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let record = HostedRecord::reservation("rbx-never-created", workspace_id, ENVIRONMENT);
        assert!(record.sandbox_id.is_none(), "a reservation has no sandbox");
        let path = record_path(&self.paths(), workspace_id, ENVIRONMENT, "stranded-launch");
        write_hosted_record(&path, &record).expect("seed reservation record");
    }

    /// Rewrite the manifest so Postgres defaults to shared preprod — the real
    /// Neura shape, and the one mode `--hosted modal` refuses outright.
    fn use_shared_postgres_manifest(&self) {
        fs::write(
            self.path().join("repobox.workspace.yml"),
            MANIFEST.replace(
                "  postgres:\n    default_mode: local",
                "  postgres:\n    default_mode: shared\n    shared: { provider: xata, database: platform, branch: preprod, role: readonly }",
            ),
        )
        .unwrap();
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
    let output = fixture.launch(DEAD_GATEWAY, DEAD_MINIO);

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

/// The Wave-1 gate's own defect, reproduced through the dispatcher: the audit's
/// sandbox exited 80s in and the gate probed its gateway for four more minutes
/// before timing out with a message asserting the sandbox was "still running".
#[test]
fn a_launch_whose_sandbox_has_already_exited_fails_fast_with_its_own_code() {
    let fixture = Fixture::new();
    let started = std::time::Instant::now();
    let output = fixture.launch_dead_sandbox();

    assert_eq!(
        output.status.code(),
        Some(1),
        "a dead sandbox is a runtime failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_sandbox_exited");
    assert_eq!(error["error"]["kind"], "runtime");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("exit code 1"),
        "the exit code the sandbox died with must be reported: {message}"
    );
    let suggestion = error["error"]["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("repobox stack status"),
        "the agent needs a read surface that confirms the death: {suggestion}"
    );
    assert!(
        suggestion.contains("repobox stack down"),
        "the record is still on disk: {suggestion}"
    );

    let stream = stream(&output);
    let liveness = events(&stream, "hosted_liveness");
    assert_eq!(liveness.len(), 1, "one poll, then the gate stops");
    assert_eq!(liveness[0]["state"], "exited");
    assert_eq!(liveness[0]["exit_code"], 1);
    assert_eq!(liveness[0]["sandbox_id"], "sb-stub-obs");
    assert_eq!(
        events(&stream, "hosted_not_ready").len(),
        1,
        "the gate must not keep probing a sandbox it knows is gone"
    );
    assert!(
        stream.iter().all(|envelope| envelope["event"] != "result"),
        "a dead sandbox must not produce a success result"
    );
    // The record survives so `stack down` can still terminate the sandbox.
    assert_eq!(fixture.hosted_record_count(), 1);
    // The whole point is that this does not spend the readiness budget.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the gate must fail fast, took {:?}",
        started.elapsed()
    );
}

/// The timeout message may only assert what a probe observed.
#[test]
fn the_readiness_timeout_reports_the_liveness_it_actually_checked() {
    let fixture = Fixture::new();
    let output = fixture.launch(DEAD_GATEWAY, DEAD_MINIO);

    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_not_ready_timeout"
    );
    let message = error_envelope(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        message.contains("still running at the last liveness check"),
        "the stub reports a live sandbox, so the message may say so: {message}"
    );
    assert!(
        !message.contains("the sandbox is still running and still recorded"),
        "the pre-Wave-2 wording asserted liveness nothing had checked: {message}"
    );
    let stream = stream(&output);
    let liveness = events(&stream, "hosted_liveness");
    assert!(!liveness.is_empty(), "the gate must report what it polled");
    assert!(liveness.iter().all(|event| event["state"] == "running"));
    assert!(liveness.iter().all(|event| event["exit_code"].is_null()));
}

/// The read surface's twin of the launch-time fix: a corpse must not read as a
/// stack that is still booting.
#[test]
fn status_reports_an_exited_sandbox_as_unhealthy_not_starting() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("STUB_SANDBOX_RUNNING", "false")
        .env("STUB_SANDBOX_RETURNCODE", "3")
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = json_data(&output);
    assert_eq!(data["liveness"]["state"], "exited");
    assert_eq!(data["liveness"]["exit_code"], 3);
    assert_eq!(
        data["runtime"]["readiness"], "not_ready",
        "readiness still reports what the gateway answered"
    );
    let api = data["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "api")
        .expect("api row");
    assert_eq!(
        api["health_state"], "unhealthy",
        "a sandbox that has exited is not still starting"
    );
}

/// A status whose HTTP probe is switched off must not silently substitute a
/// control-plane round trip for it.
#[test]
fn a_disabled_status_probe_also_skips_the_liveness_poll() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("REPOBOX_HOSTED_STATUS_PROBE", "0")
        .env("STUB_SANDBOX_RUNNING", "false")
        .env("STUB_SANDBOX_RETURNCODE", "1")
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let data = json_data(&output);
    assert_eq!(data["liveness"]["state"], "not_checked");
    assert!(data["liveness"]["exit_code"].is_null());
    assert_eq!(data["runtime"]["readiness"], "not_checked");
}

/// The audit's live P0 repro passed `--detach`, and every CI invocation passes
/// it by habit. Under `--hosted modal` the sandbox is already detached (ADR
/// 0001 §11), so the flag must not buy an exit-0 for a sandbox that never
/// served.
#[test]
fn detach_under_hosted_modal_still_waits_for_readiness_and_fails_closed() {
    let fixture = Fixture::new();
    let output = fixture.launch_detached(DEAD_GATEWAY, DEAD_MINIO);

    assert_eq!(
        output.status.code(),
        Some(1),
        "--detach must not turn a dead sandbox into a successful launch: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_not_ready_timeout"
    );
    let stream = stream(&output);
    assert!(
        !events(&stream, "hosted_not_ready").is_empty(),
        "--detach must still probe from the host"
    );
    assert!(
        stream.iter().all(|envelope| envelope["event"] != "result"),
        "a failed readiness gate must not emit a success result, detached or not"
    );
    // The sandbox is real and billable, so the record stays for `stack down`.
    assert_eq!(fixture.hosted_record_count(), 1);
}

#[test]
fn skipping_the_gate_reports_readiness_not_checked_and_never_ready() {
    let fixture = Fixture::new();
    let output = fixture.launch_without_gate(
        "https://gateway.example.modal.host",
        "https://minio.example.modal.host",
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stream = stream(&output);
    assert!(
        events(&stream, "hosted_not_ready").is_empty(),
        "an opted-out gate must not probe"
    );
    assert!(events(&stream, "hosted_ready").is_empty());

    let result = events(&stream, "result");
    assert_eq!(result.len(), 1, "one result event per launch");
    // `MutationReceipt.resource` is `#[serde(flatten)]`, so the plan's own keys
    // sit at the top of the event data.
    let runtime = &result[0]["runtime"];
    assert_eq!(
        runtime["readiness"], "not_checked",
        "a launch that skipped the gate proved nothing and must say so"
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
    let up = fixture.launch_without_gate(
        "https://gateway.example.modal.host",
        "https://minio.example.modal.host",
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
    fixture.use_shared_postgres_manifest();
    let up = fixture.launch_without_gate(
        "https://gateway.example.modal.host",
        "https://minio.example.modal.host",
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

/// Every record 0.2.0 wrote has no `db_mode`, so "absent" must not mean "leave
/// the manifest default alone" — the real Neura manifest defaults Postgres
/// to shared preprod, and `--hosted modal` refuses shared Postgres outright.
#[test]
fn status_never_reports_shared_postgres_for_a_record_written_before_db_mode_shipped() {
    let fixture = Fixture::new();
    fixture.use_shared_postgres_manifest();
    let record = fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));
    assert!(
        record.db_mode.is_none(),
        "this test only means anything for a record with no db_mode"
    );

    let output = fixture
        .command()
        .env("REPOBOX_HOSTED_STATUS_PROBE", "0")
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
        "a hosted record can never mean shared postgres; reporting it names preprod"
    );
    assert_eq!(postgres["mode_source"], "guard");
    assert!(
        data["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["mode"] != "shared"),
        "no hosted row may resolve `shared`; that is the preprod data plane"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("preprod.abhirupghosh.com"),
        "a hosted status envelope must never advertise live preprod"
    );
}

/// A record written before `create` succeeded proves no sandbox. Treating the
/// file's existence as a live stack reports `running: true` for something that
/// never existed and, worse, shadows a live *local* stack in this workspace
/// for as long as the stranded record sits there (nothing reaps it yet).
#[test]
fn a_reservation_that_never_became_a_sandbox_does_not_shadow_the_local_stack() {
    let fixture = Fixture::new();
    fixture.seed_reservation_record();

    let list = fixture
        .command()
        .args(["stack", "list", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let data = json_data(&list);
    assert_eq!(
        data["running"], false,
        "a reservation is not a running sandbox"
    );
    assert!(
        data["runtime"].is_null(),
        "there is no hosted runtime to report: {}",
        data["runtime"]
    );

    // url/logs/restart/exec must fall through to the local path rather than
    // answer for a sandbox that never existed. `url` in particular used to
    // return a success envelope holding `{gateway: null, tunnels: {}, urls:
    // {}}`.
    for argv in [
        vec!["stack", "url", "--json", "--no-input"],
        vec!["stack", "logs", "--json", "--no-input"],
        vec!["stack", "restart", "api", "--json", "--no-input"],
        vec!["stack", "exec", "--json", "--no-input", "--", "true"],
    ] {
        let output = fixture.command().args(&argv).output().unwrap();
        assert!(!output.status.success(), "{argv:?} has no stack to act on");
        let error = error_envelope(&output);
        assert_ne!(
            error["error"]["code"], "hosted_operation_unsupported",
            "{argv:?} must not name a sandbox that was never created"
        );
    }

    let status = fixture
        .command()
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    assert_eq!(
        error_envelope(&status)["error"]["code"],
        "stack_not_running",
        "with no sandbox and no local stack, status is the ordinary cold answer"
    );
}

/// `stack status` spends one host-side probe, which costs a full request
/// timeout against an unreachable gateway. Agents that poll can turn it off.
#[test]
fn the_status_probe_can_be_disabled_and_then_claims_nothing() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("REPOBOX_HOSTED_STATUS_PROBE", "0")
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = json_data(&output);
    assert_eq!(
        data["runtime"]["readiness"], "not_checked",
        "an unprobed status must not claim an observation"
    );
    let api = data["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "api")
        .expect("api row");
    assert_eq!(api["health_state"], "unknown");
}

#[test]
fn logs_restart_and_exec_refuse_honestly_instead_of_denying_the_sandbox_exists() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    // `exec` and `restart` carry their own codes so their suggestions can name
    // a concrete recovery; `logs` keeps the generic one until ADR 0001 PR5
    // implements hosted log streaming.
    for (argv, code) in [
        (
            vec!["stack", "logs", "--json", "--no-input"],
            "hosted_operation_unsupported",
        ),
        (
            vec!["stack", "restart", "api", "--json", "--no-input"],
            "hosted_restart_unsupported",
        ),
        // `exec` matters most: without the guard it runs the command on the
        // host against this workspace's shared preprod environment.
        (
            vec!["stack", "exec", "--json", "--no-input", "--", "true"],
            "hosted_exec_unsupported",
        ),
    ] {
        let output = fixture.command().args(&argv).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{argv:?} must be a usage refusal, not a not-found"
        );
        let error = error_envelope(&output);
        assert_eq!(
            error["error"]["code"], code,
            "{argv:?} must not answer stack_not_running while a hosted record exists"
        );
        // The original hazard was a suggestion that sent the agent straight
        // back to `stack up`, which answers `hosted_checkout_lock_held` while
        // the sandbox is recorded. Naming the teardown first is what makes the
        // advice terminate, so that — not the absence of `stack up` — is the
        // invariant: `restart` legitimately says "down, then up".
        let suggestion = error["error"]["suggestion"].as_str().unwrap();
        assert!(
            suggestion.contains("repobox stack down"),
            "{argv:?} suggestion must name the teardown that clears the sandbox: {suggestion}"
        );
        if let Some(up) = suggestion.find("repobox stack up") {
            assert!(
                suggestion.find("repobox stack down").unwrap() < up,
                "{argv:?} suggestion sends the agent to `stack up` before the teardown: {suggestion}"
            );
        }
    }
}
