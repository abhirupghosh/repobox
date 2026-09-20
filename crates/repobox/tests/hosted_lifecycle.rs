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
use repobox_runtime_modal::{HostedCheckoutLock, HostedRecord, record_path, write_hosted_record};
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
    /// `poll`, `logs` and `exec` are scripted from the environment so one stub
    /// can stand in for a live sandbox, for the audit's corpse, for each shape
    /// a log read can take, and for the whole exec matrix, without a second
    /// script. For `exec`: `STUB_EXEC_RETURNCODE` is the remote wait status,
    /// `STUB_EXEC_STDOUT` a literal line to emit before it,
    /// `STUB_EXEC_STDOUT_CHARS` a line of that many characters,
    /// `STUB_EXEC_WORKDIR` the directory the result claims the command ran in,
    /// and `STUB_EXEC_SLEEP` a delay for the deadline case. The request body is
    /// written to `exec-request.json` so a test can prove what argv arrived.
    ///
    /// `logs` reads exactly **one line** of stdin, like the real sidecar: the
    /// rest of the pipe is the follow-cancel channel, so a `cat >/dev/null`
    /// here would deadlock every follow.
    fn sidecar(&self, gateway: &str, minio: &str) -> PathBuf {
        let path = self.sidecar_path();
        let request_log = self.path().join("exec-request.json");
        let request_log = request_log.display();
        fs::write(
            &path,
            format!(
                r#"#!/bin/sh
if [ "$1" = "logs" ]; then
  IFS= read -r STUB_REQUEST
  case "${{STUB_LOG_MODE:-tail}}" in
    missing)
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stderr","line":"tail: cannot open /tmp/neura-logs/api.log for reading: No such file or directory"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"eof","source":"api","returncode":1}}\n'
      ;;
    slow)
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] booting"}}\n'
      sleep 3
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] a line written three seconds later"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"eof","source":"supervisor","returncode":0}}\n'
      ;;
    cancel)
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] following"}}\n'
      cat >/dev/null
      printf 'cancelled' > "$STUB_CANCEL_MARKER"
      ;;
    truncated)
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] booting"}}\n'
      ;;
    minio)
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"RootUser: rbx0a6d2cb923ea4b7f"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"RootPass: 9f2ac41be7d05a3388120e6b4fd7c19a55e3b8710d24canary"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"api request Authorization: Bearer CANARYBEARERTOKENVALUE"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"API: http://127.0.0.1:9000  Console: http://127.0.0.1:9001"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"eof","source":"minio","returncode":0}}\n'
      ;;
    supervisor_diagnostics)
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] FATAL: NEURA_MODAL_DB=xata requires DATABASE_URL from the launcher"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] WARNING no HARNESS_REPO_TOKEN/GITHUB_TOKEN - private git deps will fail"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] npm registry auth: NPM_TOKEN present for /workspace/.npmrc"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stderr","line":"    File \\"/workspace/app.py\\", line 3, in main"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"stream_error","stream":"stderr","line":"[stderr stream ended: ValueError]"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"eof","source":"supervisor","returncode":0}}\n'
      ;;
    *)
      printf '%s' "$STUB_REQUEST" > "${{STUB_REQUEST_FILE:-/dev/null}}"
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"[supervisor] booting"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"GITHUB_TOKEN=ghp-canaryvaluemustnotship"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"AuthError: token ak-canaryliveaccesstoken rejected"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"line","stream":"stdout","line":"psql postgresql://app:hunter2canary@127.0.0.1:5432/platform"}}\n'
      printf '{{"ok":true,"verb":"logs","event":"eof","source":"supervisor","returncode":0}}\n'
      ;;
  esac
  exit 0
fi
if [ "$1" = "exec" ]; then
  cat >"{request_log}"
else
  cat >/dev/null
fi
case "$1" in
  reserve) printf '{{"ok":true,"verb":"reserve"}}\n' ;;
  create) printf '{{"ok":true,"verb":"create","sandbox_id":"sb-stub-obs","sandbox_name":"rbx-stub-obs","cache_hit":false,"db_mode":"postgres","stack":"full","tunnels":{{"8080":"{gateway}","9000":"{minio}"}}}}\n' ;;
  poll)
    [ -n "${{STUB_POLL_SLEEP:-}}" ] && sleep "$STUB_POLL_SLEEP"
    printf '{{"ok":true,"verb":"poll","sandbox_id":"sb-stub-obs","running":%s,"returncode":%s}}\n' "${{STUB_SANDBOX_RUNNING:-true}}" "${{STUB_SANDBOX_RETURNCODE:-null}}" ;;
  exec)
    [ -n "$STUB_EXEC_SLEEP" ] && sleep "$STUB_EXEC_SLEEP"
    if [ -n "$STUB_EXEC_STDOUT" ]; then
      printf '{{"ok":true,"verb":"exec","event":"line","stream":"stdout","line":%s}}\n' "$STUB_EXEC_STDOUT"
    fi
    if [ -n "$STUB_EXEC_STDOUT_CHARS" ]; then
      printf '{{"ok":true,"verb":"exec","event":"line","stream":"stdout","line":"%s"}}\n' \
        "$(head -c "$STUB_EXEC_STDOUT_CHARS" /dev/zero | tr '\0' 'x')"
    fi
    printf '{{"ok":true,"verb":"exec","event":"result","sandbox_id":"sb-stub-obs","workdir":"%s","returncode":%s}}\n' \
      "${{STUB_EXEC_WORKDIR:-/workspace/platform}}" "${{STUB_EXEC_RETURNCODE:-0}}"
    ;;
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

    /// The request body the stub's `exec` verb last received.
    fn exec_request(&self) -> Value {
        let raw = fs::read_to_string(self.path().join("exec-request.json"))
            .expect("the stub sidecar recorded an exec request");
        serde_json::from_str(&raw).expect("the exec request is JSON")
    }

    /// A `stack exec` against a seeded hosted record, through the stub.
    fn exec(&self, environment: &[(&str, &str)], argv: &[&str]) -> std::process::Output {
        let sidecar = self.sidecar(DEAD_GATEWAY, DEAD_MINIO);
        let mut command = self.command();
        command.env("REPOBOX_MODAL_SIDECAR", sidecar);
        for (name, value) in environment {
            command.env(name, value);
        }
        command
            .args(["stack", "exec", "--json", "--no-input", "--"])
            .args(argv)
            .output()
            .expect("run hosted stack exec")
    }

    /// [`Self::exec`] on a `std::process::Command`, so a test can hold the
    /// child's pid and signal it. `assert_cmd` only hands back finished output.
    fn spawn_exec(&self, environment: &[(&str, &str)], argv: &[&str]) -> std::process::Child {
        let sidecar = self.sidecar(DEAD_GATEWAY, DEAD_MINIO);
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_repobox"));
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
            .env("REPOBOX_MODAL_SIDECAR", sidecar)
            .env_remove("REPOBOX_ENV")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_SHARED")
            .env_remove("REPOBOX_BRANCH")
            .env_remove("REPOBOX_OFF");
        for (name, value) in environment {
            command.env(name, value);
        }
        command
            .args(["stack", "exec", "--json", "--no-input", "--"])
            .args(argv)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn hosted stack exec")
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
            .args(["stack", "up", "--runtime", "modal", "--local", "postgres"])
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
        self.seed_record_for(ENVIRONMENT, "sb-seeded", gateway, minio)
    }

    /// Seed a hosted record for an environment other than the checkout's
    /// branch, so a test can prove `--environment` selects by name rather than
    /// by whatever branch happens to be checked out.
    fn seed_record_for(
        &self,
        environment: &str,
        sandbox_id: &str,
        gateway: Option<&str>,
        minio: Option<&str>,
    ) -> HostedRecord {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let mut record = HostedRecord::reservation_for(
            repobox_runtime_modal::PROVIDER,
            "rbx-seeded",
            workspace_id,
            environment,
        );
        record.sandbox_id = Some(sandbox_id.to_owned());
        if let Some(gateway) = gateway {
            record.tunnels.insert("8080".to_owned(), gateway.to_owned());
        }
        if let Some(minio) = minio {
            record.tunnels.insert("9000".to_owned(), minio.to_owned());
        }
        let path = record_path(&self.paths(), workspace_id, environment, "seeded-launch");
        write_hosted_record(&path, &record).expect("seed hosted record");
        record
    }

    /// A record that never became a sandbox: `create` failed after the
    /// reservation was written, so `sandbox_id` is null and no tunnel exists.
    /// `stack prune` reaps one of these once it is past its own TTL
    /// (`crates/repobox/tests/hosted_reap.rs`); until then it sits in XDG
    /// state, which is what the read surfaces below have to stay honest about.
    fn seed_reservation_record(&self) {
        let workspace_id = Uuid::parse_str(WORKSPACE_ID).unwrap();
        let record = HostedRecord::reservation_for(
            repobox_runtime_modal::PROVIDER,
            "rbx-never-created",
            workspace_id,
            ENVIRONMENT,
        );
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

    /// Whether this checkout still holds a hosted launch lock, asked of the
    /// filesystem rather than of any envelope — the lock is what refuses the
    /// *next* `stack up`, so a test that trusted the report would not be
    /// testing the thing that refuses.
    fn checkout_lock_held(&self) -> bool {
        HostedCheckoutLock::is_held(&self.paths(), self.path())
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
        suggestion.contains("repobox stack logs"),
        "an exited sandbox is diagnosed from the supervisor log: {suggestion}"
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

/// platform#250: a launch whose sandbox the control plane proved dead must hand
/// the checkout back before it returns, and say so on the stream.
///
/// The gate runs after `launch_stub_with_secrets` has retained the lock, so a
/// launch that created a sandbox and then watched it exit used to keep the lock
/// for a sandbox that could never serve. In the golden-dogfood run that filed
/// the issue, the whole launch emitted exactly one `hosted_checkout_lock` event
/// — `{"held": true}` — and four later launches on that worktree were refused.
#[test]
fn a_sandbox_that_exits_during_boot_releases_the_checkout_lock_and_reports_it() {
    let fixture = Fixture::new();
    let output = fixture.launch_dead_sandbox();

    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_sandbox_exited"
    );
    let stream = stream(&output);
    let locks = events(&stream, "hosted_checkout_lock");
    assert_eq!(
        locks.len(),
        2,
        "the contract is a `held` on acquire and a `{{held, release}}` after it \
         is let go; the issue's run emitted only the first: {locks:?}"
    );
    assert_eq!(
        locks[0]["held"], true,
        "the launch took the lock: {locks:?}"
    );
    assert_eq!(
        locks[1]["held"], false,
        "a dead sandbox has nothing left to protect: {locks:?}"
    );
    assert_eq!(
        locks[1]["release"], "released",
        "`release` says why the lock went, and this launch owned it: {locks:?}"
    );
    assert!(
        !fixture.checkout_lock_held(),
        "the lock file itself must be gone, not merely reported gone"
    );
    // The record is what `stack logs`, `stack status` and `stack down` resolve
    // through. Releasing the lock must not take it with it.
    assert_eq!(
        fixture.hosted_record_count(),
        1,
        "the record is the surviving handle on a sandbox that may still bill"
    );
}

/// The error must name the sandbox, because that name is the only handle left.
///
/// The issue's reporter had to read `sb-NbH1UABhsHMUQlEN6AWTI8` out of a
/// separate `hosted_runtime` event to inspect the corpse through the Modal SDK.
#[test]
fn the_exited_sandbox_error_names_the_sandbox_it_is_talking_about() {
    let fixture = Fixture::new();
    let output = fixture.launch_dead_sandbox();

    let message = error_envelope(&output)["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        message.contains("sb-stub-obs"),
        "the sandbox id is the handle for every follow-up: {message}"
    );
    assert!(
        message.contains("exit code 1"),
        "the exit code the sandbox died with must still be reported: {message}"
    );
    assert!(
        message.contains("lock was released"),
        "and it must say the checkout is free, because that is what makes the \
         relaunch it invites possible: {message}"
    );
}

/// platform#250's headline: *"an error's `suggestion` must be executable."*
///
/// Rather than restate the suggestion, this reads the commands out of it and
/// runs them in the order it names them, so the test fails the moment the
/// wording promises a verb this path cannot serve. In the run that filed the
/// issue both named verbs answered `stack_not_running` and suggested
/// `stack up`, which the still-held checkout lock then refused — the circular
/// refusal the fix exists to break.
#[test]
fn every_command_the_exited_sandbox_error_suggests_actually_runs() {
    let fixture = Fixture::new();
    let failed = fixture.launch_dead_sandbox();

    let suggestion = error_envelope(&failed)["error"]["suggestion"]
        .as_str()
        .expect("the exited-sandbox error carries a suggestion")
        .to_owned();
    let verbs = suggested_stack_verbs(&suggestion);
    assert!(
        verbs.contains(&"logs".to_owned()) && verbs.contains(&"down".to_owned()),
        "the suggestion should send an agent to the log and then the teardown: {suggestion}"
    );

    for verb in &verbs {
        let output = fixture
            .command()
            .env(
                "REPOBOX_MODAL_SIDECAR",
                fixture.sidecar(DEAD_GATEWAY, DEAD_MINIO),
            )
            .env("STUB_SANDBOX_RUNNING", "false")
            .env("STUB_SANDBOX_RETURNCODE", "1")
            .args(["stack", verb, "--yes", "--json", "--no-input"])
            .output()
            .unwrap_or_else(|error| panic!("run `stack {verb}`: {error}"));
        assert!(
            output.status.success(),
            "`repobox stack {verb}` is suggested by `hosted_sandbox_exited` but failed \
             ({:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        if verb == "logs" {
            // The suggestion promises "the supervisor output that ends at this
            // exit", so an empty success would satisfy the exit code and break
            // the promise.
            let stream = stream(&output);
            let lines = events(&stream, "hosted_log");
            assert!(
                !lines.is_empty(),
                "`stack logs` must actually serve the exited sandbox's output"
            );
        }
        if verb == "down" {
            let stream = stream(&output);
            assert_eq!(
                events(&stream, "hosted_record_deleted").len(),
                1,
                "the teardown the suggestion names must clear the record it names"
            );
            assert_eq!(fixture.hosted_record_count(), 0);
        }
    }
}

/// The other half of platform#250: the gate's items 2, 3, 5 and 6.
///
/// Each was a `stack up` on the worktree whose earlier launch had died, and
/// each was refused with `hosted_checkout_lock_held`. Nothing was live to
/// protect. A relaunch must simply be allowed — and it must not need the
/// `stack down` first, because that teardown is exactly what the refusal's own
/// suggestion could not reach.
#[test]
fn a_relaunch_is_accepted_on_a_worktree_whose_sandbox_died_during_boot() {
    let fixture = Fixture::new();
    fixture.launch_dead_sandbox();

    let second = fixture.launch_dead_sandbox();

    let error = error_envelope(&second);
    assert_ne!(
        error["error"]["code"], "hosted_checkout_lock_held",
        "the dead launch's lock must not refuse its own replacement: {error}"
    );
    // It fails for the honest reason — this stub's sandbox is dead too — but
    // only after getting far enough to create one, which is the proof that the
    // lock let it through.
    assert_eq!(error["error"]["code"], "hosted_sandbox_exited");
    assert_eq!(
        events(&stream(&second), "hosted_runtime").len(),
        1,
        "the relaunch reached `create`, so the checkout really was free"
    );
}

/// The guard on the fix: only a *proven* death frees the checkout.
///
/// A launch that merely ran out of readiness budget may still own a live,
/// billed sandbox. Releasing its lock would let the next `stack up` create a
/// second one, which is the concurrency the lock exists to prevent — a worse
/// bug than the deadlock this change fixes.
#[test]
fn a_readiness_timeout_keeps_the_lock_because_its_sandbox_may_still_be_running() {
    let fixture = Fixture::new();
    let output = fixture.launch(DEAD_GATEWAY, DEAD_MINIO);

    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_not_ready_timeout"
    );
    assert!(
        fixture.checkout_lock_held(),
        "an unobserved sandbox may still be alive; its checkout stays locked"
    );
    let releases = events(&stream(&output), "hosted_checkout_lock")
        .into_iter()
        .filter(|event| event.get("release").is_some())
        .count();
    assert_eq!(
        releases, 0,
        "nothing was released, so nothing may claim a release"
    );

    // And the documented recovery still works: the teardown clears both.
    let down = fixture
        .command()
        .env(
            "REPOBOX_MODAL_SIDECAR",
            fixture.sidecar(DEAD_GATEWAY, DEAD_MINIO),
        )
        .args(["stack", "down", "--yes", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        down.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&down.stderr)
    );
    assert!(!fixture.checkout_lock_held());
}

/// Every `repobox stack <verb>` a suggestion names, in the order it names them.
fn suggested_stack_verbs(suggestion: &str) -> Vec<String> {
    suggestion
        .match_indices("repobox stack ")
        .filter_map(|(at, marker)| {
            suggestion[at + marker.len()..]
                .split(|character: char| !character.is_ascii_alphanumeric() && character != '-')
                .find(|word| !word.is_empty())
                .map(str::to_owned)
        })
        .collect()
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

/// A second hosted sandbox, launched into an environment that is deliberately
/// not the checkout's branch. Issue #255: the golden-dogfood gate had just
/// launched `gd-…-primary` and `stack url` had no way to name it.
const OTHER_ENVIRONMENT: &str = "feature/hosted-obs-alt";
const OTHER_GATEWAY: &str = "https://other-gateway.example.modal.host";
const OTHER_MINIO: &str = "https://other-minio.example.modal.host";

#[test]
fn url_resolves_the_hosted_record_for_the_named_environment() {
    let fixture = Fixture::new();
    fixture.seed_record(
        Some("https://gateway.example.modal.host"),
        Some("https://minio.example.modal.host"),
    );
    fixture.seed_record_for(
        OTHER_ENVIRONMENT,
        "sb-other",
        Some(OTHER_GATEWAY),
        Some(OTHER_MINIO),
    );

    let output = fixture
        .command()
        .args([
            "stack",
            "url",
            "--environment",
            OTHER_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data = json_data(&output);
    assert_eq!(data["environment"], OTHER_ENVIRONMENT);
    assert_eq!(data["gateway"], OTHER_GATEWAY);
    assert_eq!(data["runtime"]["sandbox_id"], "sb-other");
    assert_eq!(
        data["urls"]["health"],
        format!("{OTHER_GATEWAY}/api-health"),
        "the gate curls this URL, so it must belong to the named environment"
    );
    assert_eq!(data["urls"]["minio"], OTHER_MINIO);

    // The `[BINDING]` positional still filters, now scoped to that environment.
    let filtered = fixture
        .command()
        .args([
            "stack",
            "url",
            "api",
            "--environment",
            OTHER_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        filtered.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    assert_eq!(
        json_data(&filtered)["urls"],
        serde_json::json!({"api": format!("{OTHER_GATEWAY}/api-backend/")})
    );

    // Omitting the flag keeps the pre-existing default: the checkout's branch.
    let default = fixture
        .command()
        .args(["stack", "url", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(default.status.success());
    let default = json_data(&default);
    assert_eq!(default["environment"], ENVIRONMENT);
    assert_eq!(default["gateway"], "https://gateway.example.modal.host");
}

/// `stack url` and `stack status` must not disagree about which gateway an
/// environment has: the gate reads the URL from one and the readiness verdict
/// from the other.
#[test]
fn url_and_status_report_the_same_gateway_for_the_same_environment() {
    let fixture = Fixture::new();
    fixture.seed_record_for(
        OTHER_ENVIRONMENT,
        "sb-other",
        Some(OTHER_GATEWAY),
        Some(OTHER_MINIO),
    );

    let url = fixture
        .command()
        .args([
            "stack",
            "url",
            "--environment",
            OTHER_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        url.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&url.stderr)
    );
    let status = fixture
        .command()
        // The gateway is unreachable here; skip the probe rather than spend a
        // request timeout proving something this test does not assert.
        .env("REPOBOX_HOSTED_STATUS_PROBE", "0")
        .args([
            "stack",
            "status",
            "--environment",
            OTHER_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );

    let url = json_data(&url);
    let status = json_data(&status);
    assert_eq!(url["gateway"], OTHER_GATEWAY);
    assert_eq!(url["gateway"], status["runtime"]["gateway_url"]);
    assert_eq!(url["environment"], status["environment"]);
    assert_eq!(
        url["runtime"]["sandbox_id"],
        status["runtime"]["sandbox_id"]
    );
}

/// An environment nobody launched is refused the same way by both read
/// surfaces, so an agent that can branch on `stack status` can branch on
/// `stack url` with the same code.
#[test]
fn url_refuses_an_unknown_environment_with_the_code_status_uses() {
    const UNKNOWN_ENVIRONMENT: &str = "feature/never-launched";
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let url = fixture
        .command()
        .args([
            "stack",
            "url",
            "--environment",
            UNKNOWN_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();
    let status = fixture
        .command()
        .env("REPOBOX_HOSTED_STATUS_PROBE", "0")
        .args([
            "stack",
            "status",
            "--environment",
            UNKNOWN_ENVIRONMENT,
            "--json",
            "--no-input",
        ])
        .output()
        .unwrap();

    assert!(
        !url.status.success(),
        "an unlaunched environment has no URLs to print"
    );
    assert!(!status.status.success());
    assert_eq!(
        error_envelope(&url)["error"]["code"],
        "stack_not_running",
        "stderr: {}",
        String::from_utf8_lossy(&url.stderr)
    );
    assert_eq!(
        error_envelope(&url)["error"]["code"],
        error_envelope(&status)["error"]["code"]
    );
    assert_eq!(url.status.code(), status.status.code());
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
    //
    // `exec` is the one with teeth now that it is implemented: the stub is
    // wired in and scripted to succeed, so if a phantom reservation were ever
    // treated as a sandbox this would exit 0 and emit `hosted_exec`.
    let sidecar = fixture.sidecar(DEAD_GATEWAY, DEAD_MINIO);
    for argv in [
        vec!["stack", "url", "--json", "--no-input"],
        vec!["stack", "logs", "--json", "--no-input"],
        vec!["stack", "restart", "api", "--json", "--no-input"],
        vec!["stack", "exec", "--json", "--no-input", "--", "true"],
    ] {
        let output = fixture
            .command()
            .env("REPOBOX_MODAL_SIDECAR", &sidecar)
            .env("STUB_EXEC_RETURNCODE", "0")
            .args(&argv)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{argv:?} has no stack to act on");
        let error = error_envelope(&output);
        assert_ne!(
            error["error"]["code"], "hosted_operation_unsupported",
            "{argv:?} must not name a sandbox that was never created"
        );
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("hosted_exec"),
            "{argv:?} must not run in a sandbox that was never created"
        );
    }
    assert!(
        !fixture.path().join("exec-request.json").exists(),
        "a stranded reservation must never reach the sidecar's exec verb"
    );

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

/// ADR 0001 PR5: a hosted stack's logs come from the sandbox, and every line
/// goes through the same redactor as the sidecar's stderr tail. The supervisor
/// log is the certified entrypoint's own stdout — it prints composition axes,
/// `psql` invocations and startup banners — so this is exactly the surface a
/// weaker second redactor would leak from.
#[test]
fn hosted_logs_tail_streams_the_supervisor_log_with_every_line_redacted() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("STUB_REQUEST_FILE", fixture.path().join("logs-request"))
        .args(["stack", "logs", "--tail", "50", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stream = stream(&output);

    let source = events(&stream, "hosted_log_source");
    assert_eq!(source.len(), 1, "one mapping event per read");
    assert!(source[0]["binding"].is_null(), "no binding was requested");
    assert_eq!(source[0]["source"], "supervisor");
    assert_eq!(source[0]["path"], "/tmp/neura-logs/supervisor.log");
    assert_eq!(source[0]["tail"], 50);
    assert_eq!(source[0]["follow"], false);
    assert_eq!(source[0]["sandbox_id"], "sb-seeded");

    let lines = events(&stream, "hosted_log");
    assert_eq!(lines.len(), 4);
    assert!(lines.iter().all(|line| line["binding"] == "supervisor"));
    assert!(lines.iter().all(|line| line["stream"] == "stdout"));
    assert_eq!(lines[0]["line"], "[supervisor] booting");
    // The request the sidecar really received: resolved source, bounded tail,
    // no follow, and the sandbox id from the record.
    let request: Value =
        serde_json::from_str(&fs::read_to_string(fixture.path().join("logs-request")).unwrap())
            .expect("the stub captured a JSON request line");
    assert_eq!(request["source"], "supervisor");
    assert_eq!(request["tail"], 50);
    assert_eq!(request["follow"], false);
    assert_eq!(request["sandbox_id"], "sb-seeded");

    // Layer one: a line that *names* an allowlisted secret is dropped whole.
    assert_eq!(lines[1]["line"], "[redacted: line named a secret]");
    // Layer two: a credential-shaped *value* a name list cannot see is masked,
    // and the diagnostic around it survives.
    assert_eq!(
        lines[2]["line"],
        "AuthError: token [redacted: token] rejected"
    );
    // A database URL is a whole-line drop, because the name list sees the scheme.
    assert_eq!(lines[3]["line"], "[redacted: line named a secret]");

    let serialized = String::from_utf8_lossy(&output.stdout);
    assert!(
        !serialized.contains("canary"),
        "a planted credential reached the stream"
    );
    assert!(!serialized.contains("ghp-"), "{serialized}");
    assert!(!serialized.contains("postgresql://"), "{serialized}");

    let eof = events(&stream, "hosted_log_eof");
    assert_eq!(eof.len(), 1);
    assert_eq!(eof[0]["lines"], 4);
    assert_eq!(eof[0]["exit_code"], 0);
    assert_eq!(eof[0]["reason"], "remote_exit");
    assert_eq!(eof[0]["source"], "supervisor");
}

/// Manifest binding names are what an agent reads off `stack status`; the
/// certified supervisor calls the same service something else.
#[test]
fn a_manifest_binding_name_resolves_onto_the_certified_log_file() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .args(["stack", "logs", "web", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stream = stream(&output);
    let source = events(&stream, "hosted_log_source");
    assert_eq!(source[0]["binding"], "web");
    assert_eq!(source[0]["source"], "frontend");
    assert_eq!(source[0]["path"], "/tmp/neura-logs/frontend.log");
}

/// The `MinIO` banner is the loudest leak this surface has, and it is one
/// repobox creates itself.
///
/// `MINIO_ROOT_USER` is `rbx` + `random_token(8)` and `MINIO_ROOT_PASSWORD` is
/// `random_token(24)`, both minted per launch by
/// `repobox_runtime_modal::supervisor_control_env`, for a `MinIO` the certified
/// image publishes on its own public Modal tunnel. The certified `start.sh`
/// substitutes those two values literally before it tails `minio.log` into
/// `supervisor.log`, for exactly this reason — but `minio` is a first-class
/// `stack logs` source read straight from the file, and no name stands next to
/// either value in the banner. Nothing but a shape rule can catch them.
#[test]
fn a_minio_banner_never_ships_the_root_credentials_repobox_minted() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("STUB_LOG_MODE", "minio")
        .args(["stack", "logs", "blob", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let serialized = String::from_utf8_lossy(&output.stdout);
    for canary in [
        "rbx0a6d2cb923ea4b7f",
        "9f2ac41be7d05a3388120e6b4fd7c19a55e3b8710d24canary",
        "CANARYBEARERTOKENVALUE",
    ] {
        assert!(
            !serialized.contains(canary),
            "`{canary}` reached the agent stream: {serialized}"
        );
    }
    let stream = stream(&output);
    let lines = events(&stream, "hosted_log");
    assert_eq!(lines.len(), 4);
    // The banner is still readable: only the values are gone.
    assert_eq!(lines[0]["line"], "RootUser: [redacted: credential]");
    assert_eq!(lines[1]["line"], "RootPass: [redacted: credential]");
    assert_eq!(
        lines[2]["line"],
        "api request Authorization: Bearer [redacted: credential]"
    );
    // …and a line with nothing secret on it is untouched.
    assert_eq!(
        lines[3]["line"],
        "API: http://127.0.0.1:9000  Console: http://127.0.0.1:9001"
    );
    // The two events name the same source under a key that joins.
    let source = events(&stream, "hosted_log_source");
    assert_eq!(source[0]["binding"], "blob");
    assert_eq!(source[0]["source"], "minio");
    assert!(lines.iter().all(|line| line["source"] == "minio"));
    assert!(lines.iter().all(|line| line["binding"] == "minio"));
}

/// The supervisor's own diagnostics are the reason this verb exists, and they
/// name secrets constantly without carrying one.
///
/// `hosted_sandbox_exited` and `hosted_not_ready_timeout` both send an agent to
/// `repobox stack logs`; these are the lines it is being sent to read. Every
/// one of them is a real `echo` from `scripts/modal_neura_start.sh`.
#[test]
fn the_supervisors_own_diagnostics_survive_the_redactor() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("STUB_LOG_MODE", "supervisor_diagnostics")
        .args(["stack", "logs", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stream = stream(&output);
    let lines = events(&stream, "hosted_log");
    assert_eq!(
        lines[0]["line"],
        "[supervisor] FATAL: NEURA_MODAL_DB=xata requires DATABASE_URL from the launcher"
    );
    assert_eq!(
        lines[1]["line"],
        "[supervisor] WARNING no HARNESS_REPO_TOKEN/GITHUB_TOKEN - private git deps will fail"
    );
    assert_eq!(
        lines[2]["line"],
        "[supervisor] npm registry auth: NPM_TOKEN present for /workspace/.npmrc"
    );
    // Indentation is part of a traceback frame, not noise around it.
    assert_eq!(
        lines[3]["line"],
        "    File \"/workspace/app.py\", line 3, in main"
    );
    // A broken remote stream is reported as a marker line, and counted apart
    // from the log's own lines rather than inflating them.
    assert_eq!(lines.len(), 5);
    let eof = events(&stream, "hosted_log_eof");
    assert_eq!(eof[0]["lines"], 4, "a stream failure is not a log line");
    assert_eq!(eof[0]["stream_errors"], 1);
}

/// The certified `start.sh` writes five one-shot database diagnostics under
/// `LOG_DIR` beyond the long-running services, and they are the surface that
/// explains the seed-mode failure hosted mode currently dies on.
#[test]
fn the_rls_gate_diagnostics_are_readable_log_sources() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    for (source, file) in [
        ("pg-restore", "pg-restore.log"),
        ("rls-gate-post", "rls-gate-post.log"),
        ("tenant-probe-baseline", "tenant-probe-baseline.log"),
    ] {
        let output = fixture
            .command()
            .args(["stack", "logs", source, "--json", "--no-input"])
            .output()
            .unwrap();
        assert!(output.status.success(), "`stack logs {source}` was refused");
        let stream = stream(&output);
        let event = events(&stream, "hosted_log_source");
        assert_eq!(event[0]["source"], source);
        assert_eq!(event[0]["path"], format!("/tmp/neura-logs/{file}"));
    }
}

/// `stack status` is a bounded read, and the liveness poll must not have
/// unbounded it.
///
/// Before liveness, a hosted status cost one HTTP probe with a 10s request
/// timeout. The poll runs under a 15s ceiling of its own rather than the 300s
/// control-plane deadline, and `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` can
/// lower it further — which is what makes this affordable to test. A poll that
/// does not answer is `unknown`, never a verdict.
#[test]
fn a_hung_liveness_poll_bounds_stack_status_instead_of_holding_it() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let started = std::time::Instant::now();
    let output = fixture
        .command()
        .env("STUB_POLL_SLEEP", "30")
        .env("REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS", "1")
        .env("REPOBOX_HOSTED_READY_TIMEOUT_SECONDS", "1")
        .args(["stack", "status", "--json", "--no-input"])
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    assert!(output.status.success(), "a hung poll must not fail status");
    assert!(
        elapsed < std::time::Duration::from_secs(25),
        "stack status waited {elapsed:?} on a poll that never answered"
    );
    let data = json_data(&output);
    assert_eq!(
        data["liveness"]["state"], "unknown",
        "an unmade observation is unknown, never a verdict"
    );
    assert!(data["liveness"]["exit_code"].is_null());
    // …and an unknown liveness does not turn a starting stack into a corpse.
    let api = data["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "api")
        .expect("api row");
    assert_eq!(api["health_state"], "starting");
}

/// A binding with no in-sandbox log is refused with the whole table rather
/// than answered with an empty, successful stream.
#[test]
fn a_binding_with_no_hosted_log_surface_is_refused_with_the_source_list() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .args(["stack", "logs", "redis", "--json", "--no-input"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_log_source_unknown");
    let message = error["error"]["message"].as_str().unwrap();
    for source in ["supervisor", "api", "frontend", "nginx", "frontend-build"] {
        assert!(message.contains(source), "{source} missing from {message}");
    }
    assert!(
        error["error"]["suggestion"]
            .as_str()
            .unwrap()
            .contains("repobox stack logs"),
        "the refusal must name the verb it is refusing"
    );
}

/// Honest EOF: the remote `tail`'s exit code is reported, and a non-zero one
/// is a failure rather than an empty success. The certified supervisor creates
/// each log only when it starts that service, so this is the ordinary answer
/// for a sandbox that never got that far.
#[test]
fn a_log_the_sandbox_never_created_reports_the_remote_exit_and_fails() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("STUB_LOG_MODE", "missing")
        .args(["stack", "logs", "api", "--json", "--no-input"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "a log that could not be read is a runtime failure"
    );
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_log_unavailable");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("/tmp/neura-logs/api.log"),
        "{}",
        error["error"]["message"]
    );

    let stream = stream(&output);
    let lines = events(&stream, "hosted_log");
    assert_eq!(lines.len(), 1, "the remote stderr is still surfaced");
    assert_eq!(lines[0]["stream"], "stderr");
    assert!(
        lines[0]["line"]
            .as_str()
            .unwrap()
            .contains("cannot open /tmp/neura-logs/api.log")
    );
    let eof = events(&stream, "hosted_log_eof");
    assert_eq!(eof[0]["exit_code"], 1);
    assert_eq!(eof[0]["reason"], "remote_exit");
}

/// A stream that ends without the sidecar reporting an exit must not be
/// reported as a clean finish: an exit nobody observed is `null`, not `0`.
#[test]
fn a_stream_that_ends_without_an_eof_reports_an_unknown_exit_code() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("STUB_LOG_MODE", "truncated")
        .args(["stack", "logs", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "the sidecar itself exited 0, so this is not a failure"
    );
    let stream = stream(&output);
    let eof = events(&stream, "hosted_log_eof");
    assert_eq!(eof.len(), 1);
    assert!(
        eof[0]["exit_code"].is_null(),
        "an unobserved exit must not be reported as 0"
    );
    assert_eq!(eof[0]["reason"], "stream_ended");
    assert_eq!(eof[0]["lines"], 1);
}

/// A bounded tail keeps the ordinary control-plane deadline; a follow drops it,
/// because a follow is unbounded by construction. Same stub, same three-second
/// gap, one-second deadline: the tail must time out and the follow must not.
#[test]
fn a_follow_has_no_call_deadline_while_a_bounded_tail_still_does() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let tail = fixture
        .command()
        .env("STUB_LOG_MODE", "slow")
        .env("REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS", "1")
        .args(["stack", "logs", "--json", "--no-input"])
        .output()
        .unwrap();
    assert_eq!(
        error_envelope(&tail)["error"]["code"],
        "hosted_sidecar_timeout",
        "a bounded tail must not hang forever"
    );

    let follow = fixture
        .command()
        .env("STUB_LOG_MODE", "slow")
        .env("REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS", "1")
        .args(["stack", "logs", "--follow", "--json", "--no-input"])
        .output()
        .unwrap();
    assert!(
        follow.status.success(),
        "a follow must outlive the control-plane deadline: {}",
        String::from_utf8_lossy(&follow.stderr)
    );
    let stream = stream(&follow);
    assert_eq!(events(&stream, "hosted_log_source")[0]["follow"], true);
    let lines = events(&stream, "hosted_log");
    assert_eq!(lines.len(), 2);
    assert!(
        lines[1]["line"]
            .as_str()
            .unwrap()
            .contains("three seconds later"),
        "a line written after the deadline must still arrive"
    );
}

/// ADR 0001 §11: an interrupt cancels the **remote** exec, not the sandbox, and
/// not by killing the sidecar's process group. The mechanism is that a follow
/// keeps the sidecar's stdin open and closing it is the cancel; this proves the
/// pipe really is held open, because the stub blocks on it and only writes its
/// marker once the host lets go.
#[test]
fn a_follow_that_the_host_lets_go_of_cancels_the_remote_exec_not_the_sandbox() {
    use std::io::{BufRead as _, BufReader};
    use std::sync::mpsc;

    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));
    let marker = fixture.path().join("cancel-marker");

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("repobox"))
        .current_dir(fixture.path())
        .env("HOME", fixture.path().join(".test-home"))
        .env("XDG_CONFIG_HOME", fixture.path().join(".test-xdg/config"))
        .env("XDG_STATE_HOME", fixture.path().join(".test-xdg/state"))
        .env("XDG_CACHE_HOME", fixture.path().join(".test-xdg/cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env("REPOBOX_MODAL_SIDECAR", fixture.sidecar_path())
        .env("STUB_LOG_MODE", "cancel")
        .env("STUB_CANCEL_MARKER", &marker)
        .env_remove("REPOBOX_ENV")
        .args(["stack", "logs", "--follow", "--json", "--no-input"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn a hosted follow");

    // Read on a worker so a follow that never streams fails the test instead of
    // hanging it.
    let stdout = child.stdout.take().expect("piped stdout");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    let mut streamed = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        match receiver.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(line) => {
                let carries_a_log_line = line.contains(r#""event":"hosted_log","data""#);
                streamed.push(line);
                if carries_a_log_line {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(
        streamed
            .iter()
            .any(|line| line.contains(r#""event":"hosted_log","data""#)),
        "the follow must stream before it is abandoned, saw {streamed:?}"
    );
    assert!(!marker.exists(), "the follow must still be holding stdin");

    // Let go of the host end. The sidecar is its own process group, so this
    // signal never reaches it: what reaches it is the closed pipe, which is the
    // cancel channel ADR 0001 §11 asks for in place of a process-group kill.
    child.kill().expect("stop the follow");
    let _ = child.wait();

    let mut cancelled = false;
    for _ in 0..200 {
        if marker.exists() {
            cancelled = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        cancelled,
        "closing the host's stdin must reach the sidecar as the follow cancel"
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), "cancelled");
}

/// A follow is the one hosted verb an operator ends by hand, so an interrupt
/// has to actually end it — and end it *cleanly*. Something in this process
/// already catches SIGINT, so before this test an interrupted hosted follow
/// hung until SIGKILL, which is the state an agent has no way back from.
#[test]
fn an_interrupted_follow_exits_cleanly_and_says_it_was_interrupted() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));
    let marker = fixture.path().join("interrupt-marker");
    let transcript = fixture.path().join("interrupt-stdout");

    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("repobox"))
        .current_dir(fixture.path())
        .env("HOME", fixture.path().join(".test-home"))
        .env("XDG_CONFIG_HOME", fixture.path().join(".test-xdg/config"))
        .env("XDG_STATE_HOME", fixture.path().join(".test-xdg/state"))
        .env("XDG_CACHE_HOME", fixture.path().join(".test-xdg/cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env("REPOBOX_MODAL_SIDECAR", fixture.sidecar_path())
        .env("STUB_LOG_MODE", "cancel")
        .env("STUB_CANCEL_MARKER", &marker)
        .env_remove("REPOBOX_ENV")
        .args(["stack", "logs", "--follow", "--json", "--no-input"])
        .stdout(std::fs::File::create(&transcript).unwrap())
        .spawn()
        .expect("spawn a hosted follow");
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(
        std::process::Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("send SIGINT")
            .success()
    );

    let mut exited = None;
    for _ in 0..100 {
        match child.try_wait().expect("poll the follow") {
            Some(status) => {
                exited = Some(status);
                break;
            }
            None => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
    if exited.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let status = exited.expect("SIGINT must end a hosted follow; it did not exit within 10s");
    assert!(
        status.success(),
        "a follow the operator ended is not a failure: {status:?}"
    );

    // The sidecar saw the closed pipe and cancelled the remote exec, and the
    // envelope says the stream ended because it was interrupted rather than
    // because the sandbox went away.
    assert_eq!(fs::read_to_string(&marker).unwrap(), "cancelled");
    let streamed = fs::read_to_string(&transcript).unwrap();
    let values = serde_json::Deserializer::from_str(&streamed)
        .into_iter::<Value>()
        .map(|value| value.expect("JSON stdout value"))
        .collect::<Vec<_>>();
    let eof = events(&values, "hosted_log_eof");
    assert_eq!(eof.len(), 1);
    assert_eq!(eof[0]["reason"], "interrupted");
    assert!(
        eof[0]["exit_code"].is_null(),
        "an interrupted follow stopped reading before any remote exit"
    );
    assert_eq!(eof[0]["lines"], 1);
}

/// `restart` is the one hosted stack verb still refusing, and it must refuse
/// with its own code rather than claiming the sandbox is not there.
#[test]
fn restart_refuses_honestly_instead_of_denying_the_sandbox_exists() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    // `restart` carries its own code so its suggestion can name a concrete
    // recovery. Neither `logs` nor `exec` appears here any more: PR5
    // implemented one and PR7 the other, so refusing either would be the
    // vacuous half of this test — which is why this is one verb, not a loop.
    let argv = ["stack", "restart", "api", "--json", "--no-input"];
    let output = fixture.command().args(argv).output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{argv:?} must be a usage refusal, not a not-found"
    );
    let error = error_envelope(&output);
    assert_eq!(
        error["error"]["code"], "hosted_restart_unsupported",
        "{argv:?} must not answer stack_not_running while a hosted record exists"
    );
    // The original hazard was a suggestion that sent the agent straight back to
    // `stack up`, which answers `hosted_checkout_lock_held` while the sandbox is
    // recorded. Naming the teardown first is what makes the advice terminate,
    // so that — not the absence of `stack up` — is the invariant: `restart`
    // legitimately says "down, then up".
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
    // And the recovery it names is the verb that replaced its old sibling.
    assert!(
        suggestion.contains("repobox stack exec"),
        "restart must point at the exec that now runs in the live sandbox: {suggestion}"
    );
}

/// Wave 1 fixed the local `stack exec` so a child's exit code is the process's
/// exit code. This is the hosted half of that contract: the audit's `exit 7`
/// came back from the wrong universe (the host, with the preprod bundle), and
/// it must now come back from the sandbox and still be 7.
#[test]
fn hosted_exec_propagates_the_remote_exit_code() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture.exec(
        &[("STUB_EXEC_RETURNCODE", "7")],
        &["sh", "-c", "exit 7; echo ${HOME}"],
    );
    assert_eq!(
        output.status.code(),
        Some(7),
        "the remote returncode must be the process exit code; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stream = stream(&output);
    let exec = events(&stream, "hosted_exec");
    assert_eq!(exec.len(), 1, "one hosted_exec per completed command");
    assert_eq!(exec[0]["argv_head"], "sh");
    assert_eq!(exec[0]["returncode"], 7);
    // ADR 0001 §10: `{argv_head, returncode}` and no env. `argv[0]` alone, so
    // an argument holding a credential cannot ride out on the event.
    let keys = exec[0]
        .as_object()
        .expect("hosted_exec data is an object")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(keys, ["argv_head", "returncode"]);

    let result = events(&stream, "result");
    assert_eq!(result.len(), 1, "a completed command emits one result");
    assert_eq!(result[0]["exit_code"], 7);

    // The command reached the sidecar as a vector. Nothing joined it into a
    // shell string, so the `;` in argv[2] is still inside argv[2].
    let request = fixture.exec_request();
    assert_eq!(
        request["argv"],
        serde_json::json!(["sh", "-c", "exit 7; echo ${HOME}"])
    );
    assert_eq!(request["sandbox_id"], "sb-seeded");
    assert_eq!(request["workdir"], "/workspace/platform");
    assert!(
        request["exec_timeout_seconds"].as_u64().unwrap() > 0,
        "the remote process must carry its own deadline"
    );
}

/// A zero returncode is the one answer this path must never invent: a caller
/// reads exit 0 as "the command succeeded in the sandbox".
#[test]
fn hosted_exec_without_a_returncode_fails_instead_of_reporting_success() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));
    let path = fixture.path().join("returncode-less-sidecar");
    fs::write(
        &path,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"ok\":true,\"verb\":\"exec\"}\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();

    let output = fixture
        .command()
        .env("REPOBOX_MODAL_SIDECAR", &path)
        .args(["stack", "exec", "--json", "--no-input", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_sidecar_failed");
    assert_exec_failure_spares_the_sandbox(&error);
}

/// The suggestion is the field an agent acts on, and the three sidecar codes
/// `exec` shares with `stack up` carry launch text: "clear the record the
/// failed launch left behind, then retry the launch". A failed `exec` leaves
/// nothing behind — the sandbox is live and still recorded — so that advice
/// destroys a working stack and then loops into `hosted_stack_active`, which is
/// the guaranteed-failure class the hosted audit raised.
fn assert_exec_failure_spares_the_sandbox(error: &Value) {
    let suggestion = error["error"]["suggestion"]
        .as_str()
        .expect("every catalog error carries a suggestion");
    assert!(
        suggestion.contains("do not run `repobox stack down`"),
        "an exec failure must tell an agent not to destroy the live sandbox: {suggestion}"
    );
    assert!(
        !suggestion.contains("stack down --force"),
        "an exec failure must not send an agent to destroy the live sandbox: {suggestion}"
    );
    assert!(
        !suggestion.contains("repobox stack up"),
        "an exec failure must not loop an agent into hosted_stack_active: {suggestion}"
    );
    assert!(
        suggestion.contains("repobox stack exec"),
        "an exec failure must name the command to re-run: {suggestion}"
    );
    assert!(
        suggestion.contains("still running and still recorded"),
        "an exec failure must say the sandbox survived it: {suggestion}"
    );
}

/// The receipt promises `/workspace/platform` and an agent's argv is relative
/// to the checkout, so `rm -rf build` one directory up is a different command.
/// The sidecar echoes where it actually ran and a mismatch is a failure, not a
/// silent relocation with a receipt that still claims the right directory.
#[test]
fn hosted_exec_refuses_a_command_that_ran_outside_the_checkout() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture.exec(
        &[("STUB_EXEC_RETURNCODE", "0"), ("STUB_EXEC_WORKDIR", "/")],
        &["true"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "a relocated command must not report success"
    );
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_sidecar_failed");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("instead of `/workspace/platform`"),
        "the failure must name both directories: {error}"
    );
    assert_exec_failure_spares_the_sandbox(&error);
}

/// Remote output is redacted in `repobox-runtime-modal` before it can reach
/// stdout. The host holds no secret bundle on this path, so the redactor works
/// by shape — and a line that merely *names* an allowlisted secret is dropped
/// whole rather than gambled on.
#[test]
fn hosted_exec_redacts_streamed_output() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    for (emitted, absent, expected) in [
        (
            "\"AuthError: token ghp_averyrealgithubtokenvalue rejected\"",
            "averyrealgithubtokenvalue",
            "[redacted: token]",
        ),
        (
            "\"GITHUB_TOKEN=ghp-canary-value\"",
            "ghp-canary-value",
            "[redacted: line named a secret]",
        ),
        (
            "\"psql postgres://user:p4ssw0rd-canary@db.example/app\"",
            "p4ssw0rd-canary",
            "[redacted: line named a secret]",
        ),
        // `WORKOS_API_KEY` is the first entry of the hosted allowlist, so its
        // live `sk_` value is in every sandbox and `printenv` prints it bare.
        (
            "\"sk_test_canary_workos_value_12345\"",
            "canary_workos_value",
            "[redacted: token]",
        ),
        // `NPM_TOKEN` is allowlisted too, and prints an `npm_` value.
        (
            "\"publishing with npm_canaryregistrytoken0123 now\"",
            "canaryregistrytoken",
            "[redacted: token]",
        ),
        // The shape any command that prints JSON produces. The `NAME=value`
        // rule cannot see it: the separator ends the token.
        (
            "\"{\\\"db\\\": {\\\"password\\\": \\\"p4ssw0rd-json-canary\\\"}}\"",
            "p4ssw0rd-json-canary",
            "[redacted: credential]",
        ),
        // `curl -v` echoes the request header; a JWT has no provider prefix,
        // so the header name is the only signal there is. The *value* goes and
        // the request survives: a dropped line takes the failing request with
        // it, and the credential is gone either way.
        (
            "\"> Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.canarypayload.sig\"",
            "canarypayload",
            "> Authorization: Bearer [redacted: credential]",
        ),
    ] {
        let output = fixture.exec(
            &[("STUB_EXEC_RETURNCODE", "0"), ("STUB_EXEC_STDOUT", emitted)],
            &["true"],
        );
        assert!(output.status.success(), "stub exec must succeed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains(absent), "{absent} survived: {stdout}");
        assert!(
            stdout.contains(expected),
            "expected {expected} in the redacted stream: {stdout}"
        );
        let logs = stream(&output);
        let logs = events(&logs, "log");
        assert_eq!(logs.len(), 1, "one streamed line reaches one log event");
        assert_eq!(logs[0]["service"], "sandbox");
        assert_eq!(logs[0]["stream"], "stdout");
    }
}

/// A remote command's output is caller-controlled and its budget is an hour,
/// so one line of it must cost this process a bound rather than the line.
/// `stack exec -- cat dist/bundle.js` on a minified artifact is one line.
///
/// The line here is larger than the host's raw-line byte cap, which also
/// proves the cap does not desynchronize the stream: the sidecar's structured
/// response is read off the same pipe, right after it.
#[test]
fn hosted_exec_bounds_one_enormous_output_line() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    // Inside the host's raw-line bound but far past its display bound: the
    // shipped sidecar bounds its own lines, so this is what an ordinary huge
    // line looks like by the time it arrives.
    let output = fixture.exec(
        &[
            ("STUB_EXEC_RETURNCODE", "3"),
            ("STUB_EXEC_STDOUT_CHARS", "30000"),
        ],
        &["true"],
    );
    assert_eq!(
        output.status.code(),
        Some(3),
        "the response after a huge line must still be read; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bounded = stream(&output);
    let logs = events(&bounded, "log");
    assert_eq!(logs.len(), 1);
    let line = logs[0]["line"].as_str().expect("a streamed line");
    assert_eq!(
        line.chars().count(),
        8_001,
        "the emitted line must be bounded at the display cap plus its marker"
    );
    assert!(line.ends_with('…'));
    assert_eq!(events(&bounded, "hosted_exec")[0]["returncode"], 3);

    // Past the raw-line bound too. The line is unparseable once cut, so it is
    // reported as dropped rather than silently discarded — and, critically,
    // rather than mistaken for the structured response line that follows it.
    let over_cap = fixture.exec(
        &[
            ("STUB_EXEC_RETURNCODE", "3"),
            ("STUB_EXEC_STDOUT_CHARS", "307200"),
        ],
        &["true"],
    );
    assert_eq!(
        over_cap.status.code(),
        Some(3),
        "the response after an over-cap line must still be read; stderr: {}",
        String::from_utf8_lossy(&over_cap.stderr)
    );
    let over_cap = stream(&over_cap);
    let logs = events(&over_cap, "log");
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["stream"], "stderr");
    assert!(
        logs[0]["line"]
            .as_str()
            .expect("a streamed line")
            .contains("exceeded the host's line bound"),
        "a dropped line must say so: {:?}",
        logs[0]
    );
    assert_eq!(events(&over_cap, "hosted_exec")[0]["returncode"], 3);
}

/// Layout is part of what a caller reads back from a command, so the stream
/// redactor must not collapse whitespace the way the one-line stderr redactor
/// does — while still masking the value on the same line.
#[test]
fn hosted_exec_keeps_output_layout_while_masking_values() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture.exec(
        &[
            ("STUB_EXEC_RETURNCODE", "0"),
            ("STUB_EXEC_STDOUT", "\"    indented   columns   here\""),
        ],
        &["true"],
    );
    assert!(output.status.success());
    let logs = stream(&output);
    let logs = events(&logs, "log");
    assert_eq!(logs[0]["line"], "    indented   columns   here");
}

/// A hosted exec that never returns must not hang the caller forever, and the
/// sidecar's process group is killed rather than orphaned.
#[test]
fn hosted_exec_honours_the_sidecar_deadline() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture.exec(
        &[
            ("STUB_EXEC_RETURNCODE", "0"),
            ("STUB_EXEC_SLEEP", "30"),
            // The grace window never exceeds the budget, so a one-second budget
            // is a two-second deadline rather than a 31-second one.
            ("REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS", "1"),
        ],
        &["sleep", "30"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "a timed-out sidecar is a runtime failure"
    );
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_sidecar_timeout");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("`exec`"),
        "the timeout must name the verb that hung: {error}"
    );
    assert_exec_failure_spares_the_sandbox(&error);
}

/// A caller's command has nothing to do with a cold image bake, so it carries
/// its own budget. On the shared variable alone, an operator who lowered it to
/// fail a hung launch fast silently capped every hosted test suite.
#[test]
fn the_exec_budget_is_separate_from_the_launch_budget() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    // The dedicated variable alone bounds the command.
    let output = fixture.exec(
        &[
            ("STUB_EXEC_SLEEP", "30"),
            ("REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS", "1"),
        ],
        &["sleep", "30"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        error_envelope(&output)["error"]["code"],
        "hosted_sidecar_timeout"
    );

    // And it wins over a launch budget too small for this command, which is
    // the whole point: one variable for three unrelated budgets meant tuning
    // the bake capped the test suite.
    let output = fixture.exec(
        &[
            ("STUB_EXEC_SLEEP", "2"),
            ("REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS", "1"),
            ("REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS", "60"),
        ],
        &["sleep", "2"],
    );
    assert!(
        output.status.success(),
        "the exec budget must override the shared one; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The sidecar itself never started: uv, Python, or the script is missing. The
/// envelope is `hosted_sdk_unavailable`, and its launch suggestion is the third
/// one that would have an agent tear down a healthy sandbox.
#[test]
fn hosted_exec_without_a_sidecar_still_spares_the_sandbox() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("REPOBOX_MODAL_SIDECAR", "/nonexistent/sidecar-is-missing")
        .args(["stack", "exec", "--json", "--no-input", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let error = error_envelope(&output);
    assert_eq!(error["error"]["code"], "hosted_sdk_unavailable");
    assert_exec_failure_spares_the_sandbox(&error);
}

/// Ctrl-C must answer. `app::run` cancels the operation token for every stack
/// verb, but the hosted exec path never read it, so an interrupt was swallowed
/// and the caller waited out the whole command and then read exit 0 — measured
/// at 59s of a 60s command. The local `stack exec` honours Ctrl-C, so this was
/// a silent divergence from the path hosted exec claims parity with.
#[test]
fn hosted_exec_answers_an_interrupt_instead_of_waiting_out_the_command() {
    let fixture = Fixture::new();
    fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let child = fixture.spawn_exec(&[("STUB_EXEC_SLEEP", "20")], &["sleep", "20"]);
    // The signal handler is installed when the stack verb starts, so give the
    // process time to reach it; before that, the default disposition applies.
    std::thread::sleep(std::time::Duration::from_millis(1_500));
    let started = std::time::Instant::now();
    let signalled = std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("send SIGINT");
    assert!(signalled.success(), "SIGINT was not delivered");
    let output = child.wait_with_output().expect("the interrupted process");
    let elapsed = started.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "the interrupt must not wait out the command: {elapsed:?}"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "an interrupt is a runtime failure, not a success; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let error: Value = serde_json::from_slice(&output.stderr).expect("an error envelope");
    assert_eq!(error["error"]["code"], "operation_interrupted");
    // The *message* has to be honest too, not just the suggestion. The shared
    // `operation_interrupted` text ends "cleanup completed", which on this path
    // asserts something nobody checked: the command is still running inside a
    // sandbox this process stopped waiting on. A reader who trusts the message
    // and a reader who trusts the suggestion must not come away with two
    // different accounts of the same interrupt.
    let message = error["error"]["message"].as_str().expect("a message");
    assert!(
        !message.contains("cleanup completed"),
        "the interrupt claims a cleanup that never happened: {message}"
    );
    assert!(
        message.contains("exit status is unknown"),
        "the interrupt must say the command's outcome is unknown: {message}"
    );
    assert!(
        message.contains("keeps running"),
        "the message must say the remote command survives the interrupt: {message}"
    );
    let suggestion = error["error"]["suggestion"].as_str().expect("a suggestion");
    assert!(
        suggestion.contains("still running and still recorded"),
        "an interrupt leaves the sandbox up and must say so: {suggestion}"
    );
    assert!(
        suggestion.contains("keeps running until its own deadline"),
        "the interrupt must not overclaim what it cancelled: {suggestion}"
    );
}

/// `--dry-run` on a hosted stack previews and touches nothing: no sidecar, no
/// Modal, no secret store. ADR 0001 A4 refused this preview while hosted exec
/// did not exist; now it describes a command that can actually run.
#[test]
fn hosted_exec_dry_run_contacts_nothing() {
    let fixture = Fixture::new();
    let record = fixture.seed_record(Some(DEAD_GATEWAY), Some(DEAD_MINIO));

    let output = fixture
        .command()
        .env("REPOBOX_MODAL_SIDECAR", "/nonexistent/sidecar-must-not-run")
        .args([
            "stack",
            "exec",
            "--dry-run",
            "--json",
            "--no-input",
            "--",
            "pytest",
            "-q",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "a preview succeeds; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stream = stream(&output);
    let result = events(&stream, "result");
    assert_eq!(result.len(), 1);
    let resource = &result[0];
    assert_eq!(resource["executed"], false);
    assert_eq!(resource["argv_head"], "pytest");
    assert_eq!(resource["workdir"], "/workspace/platform");
    assert_eq!(
        resource["runtime"]["sandbox_id"],
        record.sandbox_id.unwrap()
    );
    assert_eq!(resource["runtime"]["readiness"], "not_checked");
    assert!(
        !fixture.path().join("exec-request.json").exists(),
        "a preview must not invoke the sidecar"
    );
}
