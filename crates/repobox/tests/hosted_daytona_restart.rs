#![cfg(unix)]

//! `stack restart` and `stack sync --restart` against a recorded Daytona
//! sandbox, through the real dispatcher and a stub sidecar on the
//! `REPOBOX_DAYTONA_SIDECAR` seam.
//!
//! The defect this verb exists for (repobox#300) was observed live on
//! 2026-09-20: a frontend edit was synced into a running sandbox, the new
//! source was on disk, and the served page kept the old marker through sixty
//! seconds of polling. The frontend serves a production build through
//! `next start` and the api runs `uvicorn` without `--reload`, so neither picks
//! up new source on its own; only `stack down` plus `stack up` — 85 seconds and
//! a discarded warm database — made the edit visible.
//!
//! So what is pinned here is not "a command exists" but the four things that
//! make the command trustworthy:
//!
//! * the argv that reaches the sandbox is the supervisor's restart script and
//!   the service the caller named, in `/workspace/platform`;
//! * a checkout whose supervisor predates the restart contract is refused
//!   BEFORE anything is uploaded, rather than by a non-zero exit inside the
//!   sandbox;
//! * a failure carries the `reason=` the script printed and a suggestion that
//!   does **not** send an agent to tear down a sandbox that is still running;
//! * an unknown service is refused by name, with the four it takes.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use repobox_core::paths::RepoboxPaths;
use repobox_runtime_hosted::record::{HostedRecord, record_path, write_hosted_record};
use serde_json::Value;
use uuid::Uuid;

const ENVIRONMENT: &str = "feature/daytona-restart";
const WORKSPACE_ID: &str = "0a6d2cb9-23ea-4b7f-a74f-70855a32e681";
const SANDBOX_ID: &str = "sb-restart-fixture";

const MANIFEST: &str = r#"version: 1
workspace:
  id: 0a6d2cb9-23ea-4b7f-a74f-70855a32e681
  name: hosted-restart
members:
  - { name: backend, repo: abhirupghosh/hosted-restart, path: ., git: { base_branch: main } }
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
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
  generated_stable: []
  overrides: {}
"#;

/// A supervisor at the revision a restart needs, with the marker the launcher
/// greps for. The body is irrelevant — nothing in this test runs it — and the
/// marker is the entire contract.
fn supervisor_at(revision: u32) -> String {
    format!("#!/usr/bin/env bash\n# repobox-start-contract: {revision}\nexit 0\n")
}

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new(contract: u32) -> Self {
        let directory = tempfile::tempdir().expect("daytona restart fixture");
        let root = directory.path();
        let init = std::process::Command::new("git")
            .current_dir(root)
            .args(["init", "-q", "-b", ENVIRONMENT, "."])
            .status()
            .expect("git init");
        assert!(init.success(), "git init failed for the restart fixture");
        fs::write(root.join("repobox.workspace.yml"), MANIFEST).unwrap();
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(
            root.join("scripts/modal_neura_start.sh"),
            supervisor_at(contract),
        )
        .unwrap();
        fs::write(
            root.join("secret-bundle.json"),
            r#"{"WORKOS_API_KEY":"fixture-not-a-real-value"}"#,
        )
        .unwrap();
        let fixture = Self { directory };
        fixture.write_sidecar();
        fixture.seed_record();
        fixture.seed_record_booted_from_checkout(contract);
        fixture
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn sidecar_path(&self) -> PathBuf {
        self.path().join("stub-daytona-sidecar")
    }

    /// A stub `REPOBOX_DAYTONA_SIDECAR` answering the three verbs a restart can
    /// reach, in the envelope the real `daytona_sidecar.py` emits.
    ///
    /// `exec` is the one that matters: it records its request so a test can
    /// prove which argv and which workdir arrived, emits whatever lines
    /// `STUB_RESTART_LINE` names, and exits with `STUB_EXEC_RETURNCODE`.
    fn write_sidecar(&self) {
        let path = self.sidecar_path();
        let request_log = self.path().join("exec-request.json");
        let call_log = self.path().join("calls.log");
        fs::write(
            &path,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$1" >> "{calls}"
if [ "$1" = "exec" ]; then
  IFS= read -r STUB_REQUEST
  printf '%s' "$STUB_REQUEST" > "{request}"
  if [ -n "${{STUB_RESTART_LINE:-}}" ]; then
    printf '{{"ok":true,"verb":"exec","event":"line","stream":"stdout","line":"%s"}}\n' "$STUB_RESTART_LINE"
  fi
  if [ -n "${{STUB_RESTART_REASON:-}}" ]; then
    printf '{{"ok":true,"verb":"exec","event":"line","stream":"stdout","line":"[restart] reason=%s"}}\n' "$STUB_RESTART_REASON"
  fi
  printf '{{"ok":true,"verb":"exec","event":"result","sandbox_id":"{sandbox}","workdir":"/workspace/platform","returncode":%s}}\n' "${{STUB_EXEC_RETURNCODE:-0}}"
  exit 0
fi
cat >/dev/null
case "$1" in
  poll) printf '{{"ok":true,"verb":"poll","sandbox_id":"{sandbox}","repobox_state":"%s"}}\n' "${{STUB_SANDBOX_STATE:-running}}" ;;
  preview)
    ports="${{STUB_PREVIEW_PORTS:-8080}}"
    rows=""
    for port in $ports; do
      [ -n "$rows" ] && rows="$rows,"
      rows="$rows{{\"port\":$port,\"host\":\"https://$port-{sandbox}.example.invalid\",\"signed_url\":\"https://$port-{sandbox}.example.invalid/?token=x\",\"expires_at\":\"2099-01-01T00:00:00Z\"}}"
    done
    printf '{{"ok":true,"verb":"preview","public":true,"previews":[%s]}}\n' "$rows" ;;
  *) printf '{{"ok":false,"error":"unsupported stub verb: %s"}}\n' "$1"; exit 1 ;;
esac
"#,
                calls = call_log.display(),
                request = request_log.display(),
                sandbox = SANDBOX_ID,
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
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

    fn seed_record(&self) {
        self.seed_record_for(repobox_runtime_daytona::PROVIDER);
    }

    /// Stamp the record the way a launch from this fixture's checkout would:
    /// the supervisor it booted is the one the checkout carries.
    fn seed_record_booted_from_checkout(&self, contract: u32) {
        self.seed_record_booted_at(Some(contract));
    }

    /// Stamp the contract the RUNNING supervisor booted from, which is what a
    /// restart is gated on. `None` is the shape of a record written before that
    /// field shipped.
    fn seed_record_booted_at(&self, booted: Option<u32>) {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let path = record_path(
            &self.paths(),
            repobox_runtime_daytona::PROVIDER,
            workspace_id,
            ENVIRONMENT,
            "restart-launch",
        );
        let mut record: HostedRecord =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        record.start_contract = booted;
        write_hosted_record(&path, &record).expect("restamp the record");
    }

    fn seed_record_for(&self, provider: &str) {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let mut record =
            HostedRecord::reservation_for(provider, "rbx-restart", workspace_id, ENVIRONMENT);
        record.sandbox_id = Some(SANDBOX_ID.to_owned());
        record.ports = vec![8080, 9000];
        let path = record_path(
            &self.paths(),
            provider,
            workspace_id,
            ENVIRONMENT,
            "restart-launch",
        );
        write_hosted_record(&path, &record).expect("seed daytona record");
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
            .env("REPOBOX_DAYTONA_SIDECAR", self.sidecar_path())
            .env("DAYTONA_API_KEY", "fixture-not-a-real-key")
            .env("NEURA_MODAL_FRONTEND_ROOT", self.path())
            // The legs are proven by `hosted_ready` in the launch tests and by
            // `RestartTarget::legs` in the runtime crate's own unit tests. Here
            // they would be a 45-minute wait on a host that serves nothing.
            .env("REPOBOX_HOSTED_SKIP_READY", "1")
            .env_remove("REPOBOX_ENV")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_SHARED")
            .env_remove("REPOBOX_BRANCH")
            .env_remove("REPOBOX_OFF");
        command
    }

    fn restart(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut command = self.command();
        command.args(["stack", "restart"]).args(args);
        for (name, value) in envs {
            command.env(name, value);
        }
        command
            .args(["--json", "--no-input"])
            .output()
            .expect("run stack restart")
    }

    /// The request body the stub's `exec` verb last received, or `None` when no
    /// command ever reached the sandbox.
    fn exec_request(&self) -> Option<Value> {
        fs::read_to_string(self.path().join("exec-request.json"))
            .ok()
            .map(|raw| serde_json::from_str(&raw).expect("the exec request is JSON"))
    }

    fn sidecar_calls(&self) -> Vec<String> {
        fs::read_to_string(self.path().join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// Every JSONL line the command printed on stdout.
fn events(output: &std::process::Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn events_named<'a>(events: &'a [Value], name: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event.get("event").and_then(Value::as_str) == Some(name))
        .collect()
}

/// The human sentence an envelope carries. `message` is the shipped key; the
/// fallback keeps this readable if the envelope is ever widened.
fn error_message(error: &Value) -> &str {
    error["error"]["message"]
        .as_str()
        .or_else(|| error["error"]["summary"].as_str())
        .unwrap_or_default()
}

/// The final receipt, which `Output::data` pretty-prints across several lines
/// rather than as one JSONL record — so it cannot be read line by line the way
/// the streamed events above can.
fn receipt(output: &std::process::Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let start = stdout.rfind("\n{\n").map_or(0, |index| index + 1);
    serde_json::from_str(stdout[start..].trim())
        .unwrap_or_else(|error| panic!("no receipt in stdout ({error}): {stdout}"))
}

fn error_envelope(output: &std::process::Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .or_else(|| events(output).into_iter().next_back())
        .unwrap_or_else(|| panic!("no JSON error envelope in: {stderr}"))
}

#[test]
fn a_restart_runs_the_supervisors_script_for_the_named_service() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(
        &["frontend"],
        &[("STUB_RESTART_LINE", "[restart] frontend: build complete")],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let request = fixture
        .exec_request()
        .expect("a command reached the sandbox");
    assert_eq!(
        request["argv"],
        serde_json::json!([
            "bash",
            "/workspace/platform/scripts/modal_neura_restart.sh",
            "frontend"
        ]),
        "the argv must be the supervisor's own restart entrypoint and one service"
    );
    assert_eq!(
        request["workdir"], "/workspace/platform",
        "a restart runs where the checkout is"
    );
    assert_eq!(request["sandbox_id"], SANDBOX_ID);
}

#[test]
fn the_scripts_own_output_is_streamed_as_it_arrives() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(&["api"], &[("STUB_RESTART_LINE", "[restart] api: healthy")]);
    assert_eq!(output.status.code(), Some(0));
    let events = events(&output);
    let started = events_named(&events, "hosted_restart_start");
    assert_eq!(started.len(), 1, "one start event per service");
    assert_eq!(started[0]["data"]["service"], "api");
    let logs = events_named(&events, "hosted_log");
    assert!(
        logs.iter()
            .any(|event| event["data"]["line"] == "[restart] api: healthy"),
        "the script's progress must reach the caller, not a buffer: {events:#?}"
    );
    assert_eq!(
        logs[0]["data"]["source"], "restart",
        "the source distinguishes restart output from `stack logs` output"
    );
    let done = events_named(&events, "hosted_restart_done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["data"]["service"], "api");
    assert_eq!(
        done[0]["data"]["legs"],
        serde_json::json!(["gateway"]),
        "an api restart re-proves /api-health and nothing else"
    );
}

#[test]
fn omitting_the_service_restarts_everything() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(&[], &[]);
    assert_eq!(output.status.code(), Some(0));
    let request = fixture
        .exec_request()
        .expect("a command reached the sandbox");
    assert_eq!(
        request["argv"][2], "all",
        "a bare restart is every service, in the order the supervisor starts them"
    );
}

#[test]
fn an_unknown_service_is_refused_by_name_before_anything_is_sent() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(&["frontned"], &[]);
    assert_eq!(output.status.code(), Some(2), "a typo is a usage refusal");
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "cli_usage_error");
    let message = error_message(&error);
    assert!(message.contains("frontned"), "{message}");
    for service in ["frontend", "api", "worker", "all"] {
        assert!(
            message.contains(service),
            "the refusal must list what it takes: {message}"
        );
    }
    assert!(
        fixture.exec_request().is_none(),
        "a refused service must not reach the sandbox"
    );
}

#[test]
fn a_checkout_that_predates_the_restart_contract_is_refused_before_the_sandbox_is_touched() {
    let fixture = Fixture::new(2);
    let output = fixture.restart(&["frontend"], &[]);
    assert_eq!(output.status.code(), Some(2));
    let error = error_envelope(&output);
    assert_eq!(
        error["error"]["code"], "hosted_start_script_incompatible",
        "the marker refusal is the launch's code, at its own floor"
    );
    let message = error_message(&error);
    assert!(
        message.contains("predates the restart contract"),
        "the message must say what is missing rather than name a number: {message}"
    );
    // The message and the suggestion must prescribe the SAME recovery. They
    // disagreed once — the message said `stack down` + `stack up` while the
    // suggestion said one resume — and an agent acting on the message would
    // have torn down a healthy sandbox to fix a thing a resume fixes.
    assert!(
        message.contains("stack up --runtime daytona") && !message.contains("stack down"),
        "the message must name the resume, and must not send anyone to a teardown: {message}"
    );
    let suggestion = error["error"]["suggestion"].as_str().unwrap_or_default();
    assert!(
        suggestion.contains("RESUMES this sandbox") && !suggestion.contains("stack down"),
        "and the suggestion must say the same thing: {suggestion}"
    );
    assert!(
        fixture.exec_request().is_none(),
        "a refused contract must cost no round trip into the sandbox"
    );
}

#[test]
fn the_running_supervisors_contract_decides_not_the_checkouts() {
    // The checkout is at 3 and the sandbox is RUNNING a supervisor that booted
    // at 2, which wrote none of the relaunch snippets a restart re-executes.
    // Gating on the checkout would pass, upload, and only then fail inside the
    // sandbox — the pre-upload refusal this promises not to skip.
    let fixture = Fixture::new(3);
    fixture.seed_record_booted_at(Some(2));
    let output = fixture.restart(&["frontend"], &[]);
    assert_eq!(output.status.code(), Some(2));
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_start_script_incompatible");
    let message = error_message(&error);
    assert!(
        message.contains("RUNNING a supervisor booted at"),
        "the message must name what the sandbox is running, not what the checkout says: {message}"
    );
    assert!(
        message.contains("does not update the supervisor already running"),
        "and say why updating the checkout did not help: {message}"
    );
    assert!(
        fixture.exec_request().is_none(),
        "a refused contract must cost no round trip into the sandbox"
    );
}

#[test]
fn a_record_that_cannot_prove_its_boot_contract_is_refused() {
    // The first attempt fell back to the checkout's marker so as not to refuse
    // every pre-existing sandbox. That was optimistic in exactly the case where
    // it is wrong: every record without the field was written before this verb
    // existed, so those sandboxes run a pre-restart supervisor and the fallback
    // said "go ahead" for all of them — buying a 46 MiB upload and a failure
    // inside the sandbox instead of a refusal.
    let fixture = Fixture::new(3);
    fixture.seed_record_booted_at(None);
    let output = fixture.restart(&["api"], &[]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "a checkout at 3 says nothing about a sandbox that was already up"
    );
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_start_script_incompatible");
    let message = error_message(&error);
    assert!(
        message.contains("before repobox recorded which supervisor contract"),
        "the message must say what could not be proven: {message}"
    );
    let suggestion = error["error"]["suggestion"].as_str().unwrap_or_default();
    assert!(
        suggestion.contains("RESUMES this sandbox"),
        "the remedy is one resume, not a teardown, and it must say so: {suggestion}"
    );
    assert!(
        fixture.exec_request().is_none(),
        "and it must cost no round trip into the sandbox"
    );
}

#[test]
fn a_leg_with_no_published_preview_is_a_failure_not_a_skip() {
    // `gate_hosted_daytona_legs` skips a leg whose port published no preview,
    // which is right for a launch and wrong here: a restart that skipped
    // /sign-in would report success for a frontend nobody checked.
    let fixture = Fixture::new(3);
    fixture.seed_record_booted_at(Some(3));
    let mut command = fixture.command();
    let output = command
        // The gate must actually run for this case, so the skip is lifted.
        .env_remove("REPOBOX_HOSTED_SKIP_READY")
        .env("STUB_PREVIEW_PORTS", "9000")
        .args(["stack", "restart", "frontend", "--json", "--no-input"])
        .output()
        .expect("run stack restart");
    assert_eq!(output.status.code(), Some(2));
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_preview_unavailable");
    let message = error_message(&error);
    assert!(
        message.contains("8080"),
        "the message must name the ports that WERE published: {message}"
    );
    let suggestion = error["error"]["suggestion"].as_str().unwrap_or_default();
    assert!(!suggestion.is_empty(), "every refusal carries an action");
}

#[test]
fn a_second_write_verb_waits_and_is_then_refused() {
    // Two concurrent syncs apply bundles built from different snapshots and the
    // loser's `synced_commits` survives, so the next thin bundle names a
    // prerequisite the sandbox does not hold. The lock is held across the whole
    // read-change-write path; here it is held by this test instead.
    let fixture = Fixture::new(3);
    fixture.seed_record_booted_at(Some(3));
    let lock_dir = fixture
        .paths()
        .workspace_state(Uuid::parse_str(WORKSPACE_ID).unwrap(), ENVIRONMENT)
        .join("hosted")
        .join(repobox_runtime_daytona::PROVIDER);
    fs::create_dir_all(&lock_dir).unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_dir.join("hosted-write.lock"))
        .unwrap();
    // Bound, not dropped: an unbound guard releases the lock on the same line.
    let guard = nix::fcntl::Flock::lock(held, nix::fcntl::FlockArg::LockExclusiveNonblock)
        .map_err(|(_, error)| error)
        .expect("hold the environment's write lock");
    let output = fixture.restart(&["api"], &[]);
    drop(guard);
    assert_ne!(
        output.status.code(),
        Some(0),
        "a restart must not proceed while another write verb holds the environment"
    );
    assert!(
        fixture.exec_request().is_none(),
        "and it must not have touched the sandbox first"
    );
}

#[test]
fn a_revision_two_checkout_still_launches_even_though_it_cannot_restart() {
    // The floors are separate on purpose: a revision-2 supervisor boots
    // perfectly and must keep booting, it simply wrote no relaunch snippets.
    const {
        assert!(
            repobox_runtime_hosted::supervisor::REQUIRED_START_CONTRACT
                < repobox_runtime_hosted::supervisor::REQUIRED_RESTART_CONTRACT,
            "a restart's floor must be above a launch's, never equal to it"
        );
    }
    let fixture = Fixture::new(2);
    assert!(
        repobox_runtime_hosted::supervisor::ensure_start_contract(fixture.path()).is_ok(),
        "the launch floor must still accept the checkout the restart floor refuses"
    );
}

#[test]
fn a_failed_restart_names_the_reason_and_leaves_the_sandbox_alone() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(
        &["frontend"],
        &[
            ("STUB_EXEC_RETURNCODE", "1"),
            ("STUB_RESTART_REASON", "restart_frontend_build_failed"),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "a service that did not come back is a runtime failure, not a usage one"
    );
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_restart_failed");
    let message = error_message(&error);
    assert!(
        message.contains("restart_frontend_build_failed"),
        "the reason the script printed is the cause an agent acts on: {message}"
    );
    let suggestion = error["error"]["suggestion"].as_str().unwrap_or_default();
    assert!(
        !suggestion.contains("stack down")
            || suggestion.contains("do not run `repobox stack down`"),
        "the sandbox survives a failed restart; the suggestion must not tear it down: {suggestion}"
    );
}

#[test]
fn a_failure_with_no_reason_says_so_rather_than_inventing_one() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(&["api"], &[("STUB_EXEC_RETURNCODE", "9")]);
    assert_eq!(output.status.code(), Some(1));
    let error = error_envelope(&output);
    let message = error_message(&error);
    assert!(
        message.contains("named no reason") && message.contains('9'),
        "an exit code without a reason means the script died before naming one: {message}"
    );
}

#[test]
fn a_runtime_the_record_contradicts_is_refused() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(&["api", "--runtime", "modal"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_operation_unsupported",
        "a --runtime on a write verb is a claim about this sandbox, and it is wrong"
    );
}

#[test]
fn a_modal_record_keeps_its_own_refusal() {
    let fixture = Fixture::new(3);
    // Two records is not the shape under test: replace the Daytona one.
    let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
    fs::remove_file(record_path(
        &fixture.paths(),
        repobox_runtime_daytona::PROVIDER,
        workspace_id,
        ENVIRONMENT,
        "restart-launch",
    ))
    .expect("drop the daytona record");
    fixture.seed_record_for(repobox_runtime_modal::PROVIDER);
    let output = fixture.restart(&["api"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_restart_unsupported",
        "Modal's entrypoint IS the sandbox, and that refusal is the shipped answer"
    );
}

#[test]
fn a_stopped_sandbox_is_refused_rather_than_restarted_into() {
    let fixture = Fixture::new(3);
    let output = fixture.restart(&["api"], &[("STUB_SANDBOX_STATE", "stopped")]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_sandbox_stopped",
        "a stopped sandbox has a filesystem and no processes to restart"
    );
    assert!(
        fixture.exec_request().is_none(),
        "the phase is polled before anything is run"
    );
}

#[test]
fn a_dry_run_plans_and_changes_nothing() {
    let fixture = Fixture::new(3);
    let mut command = fixture.command();
    let output = command
        .args([
            "stack",
            "restart",
            "frontend",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run stack restart --dry-run");
    assert_eq!(output.status.code(), Some(0));
    assert!(
        fixture.exec_request().is_none(),
        "a dry run must not run the script"
    );
    assert!(
        fixture.sidecar_calls().is_empty(),
        "a dry run must not reach the control plane at all: {:?}",
        fixture.sidecar_calls()
    );
    let receipt = receipt(&output);
    let resource = receipt
        .pointer("/data")
        .cloned()
        .unwrap_or_else(|| panic!("a mutation receipt carries its resource: {receipt}"));
    assert_eq!(resource["dry_run"], true);
    assert_eq!(resource["restarted"], false);
    assert_eq!(resource["service"], "frontend");
    assert_eq!(
        resource["legs"],
        serde_json::json!(["gateway", "frontend"]),
        "the plan names the legs a real run would re-prove"
    );
}

#[test]
fn sync_restart_refuses_the_contract_before_it_uploads_anything() {
    // The ordering is the claim: an agent that asked for a live edit must not
    // pay for a 46 MiB upload and then be told the restart was never possible.
    let fixture = Fixture::new(2);
    let mut command = fixture.command();
    let output = command
        .args(["stack", "sync", "--restart", "--json", "--no-input"])
        .output()
        .expect("run stack sync --restart");
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_start_script_incompatible"
    );
    let calls = fixture.sidecar_calls();
    assert!(
        !calls.iter().any(|call| call.starts_with("bundle")),
        "nothing may be bundled or pushed once the restart is known to be impossible: {calls:?}"
    );
}
