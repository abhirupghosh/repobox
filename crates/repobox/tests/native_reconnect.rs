#![cfg(unix)]

use std::fs;
use std::io::{BufRead as _, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

const ENVIRONMENT: &str = "feature/native-reconnect";
const WORKSPACE_ID: &str = "02f589ba-d96c-4d8f-a498-705bbd3f25c2";
const SECRET: &str = "native-reconnect-secret-sentinel";

struct Fixture {
    root: tempfile::TempDir,
    bin: PathBuf,
    crash_stage: Option<String>,
}

impl Fixture {
    fn state_search_root(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        {
            return self
                .root
                .path()
                .join("home/Library/Application Support/dev.abhirupghosh.repobox");
        }
        #[cfg(not(target_os = "macos"))]
        self.root.path().join("xdg/state")
    }

    fn new(command: &str) -> Self {
        Self::new_with_stage(command, None)
    }

    fn new_with_stage(command: &str, crash_stage: Option<&str>) -> Self {
        let root = tempfile::tempdir().expect("create Native reconnect fixture");
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).expect("create fixture bin directory");
        let infisical = bin.join("infisical");
        fs::write(
            &infisical,
            format!(
                "#!/bin/sh\nprintf 'REPOBOX_WORKSPACE_MASTER_KEY=fixture-master\\0TEST_SECRET={SECRET}\\0'\n"
            ),
        )
        .expect("write fake Infisical executable");
        fs::set_permissions(&infisical, fs::Permissions::from_mode(0o700))
            .expect("secure fake Infisical executable");
        let manifest = format!(
            r"version: 1
workspace:
  id: {WORKSPACE_ID}
  name: native-reconnect
members:
  - name: app
    repo: abhirupghosh/native-reconnect-fixture
    path: .
    git: {{ base_branch: main }}
data:
  base_environment: preprod
bindings:
  app:
    member: app
    role: queue_consumer
    local:
      exec: [sh, -c, {command:?}]
state: {{}}
secrets:
  source: infisical
  paths: {{ backend: /api, frontend: /frontend, tooling: /repobox }}
  generated_stable: []
  overrides: {{}}
"
        );
        fs::write(root.path().join("repobox.workspace.yml"), manifest)
            .expect("write fixture workspace manifest");
        Self {
            root,
            bin,
            crash_stage: crash_stage.map(str::to_owned),
        }
    }

    fn command_with_stage(&self, include_stage: bool) -> Command {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_repobox"));
        command
            .current_dir(self.root.path())
            .env("HOME", self.root.path().join("home"))
            .env("XDG_CONFIG_HOME", self.root.path().join("xdg/config"))
            .env("XDG_STATE_HOME", self.root.path().join("xdg/state"))
            .env("XDG_CACHE_HOME", self.root.path().join("xdg/cache"))
            .env("PATH", path)
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_BRANCH")
            .env_remove("REPOBOX_ENV");
        if include_stage && let Some(stage) = &self.crash_stage {
            command.env("REPOBOX_TEST_STACK_CRASH_STAGE", stage);
        }
        command
    }

    fn command(&self) -> Command {
        self.command_with_stage(true)
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("run repobox")
    }

    fn run_without_stage(&self, args: &[&str]) -> Output {
        self.command_with_stage(false)
            .args(args)
            .output()
            .expect("run repobox without injected stage")
    }

    fn start(&self) -> Value {
        let output = self.run(&[
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "app",
            "--detach",
            "--yes",
            "--json",
            "--no-input",
        ]);
        assert_success(&output, "stack up --detach");
        self.state()
    }

    fn state_path(&self) -> PathBuf {
        fn visit(path: &Path) -> Option<PathBuf> {
            for entry in fs::read_dir(path).ok()? {
                let entry = entry.ok()?;
                let path = entry.path();
                if path.file_name().and_then(|name| name.to_str()) == Some("state.json")
                    && path
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|name| name.to_str())
                        == Some("stack")
                {
                    return Some(path);
                }
                if path.is_dir()
                    && let Some(found) = visit(&path)
                {
                    return Some(found);
                }
            }
            None
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(path) = visit(&self.state_search_root()) {
                return path;
            }
            assert!(
                Instant::now() < deadline,
                "durable Native state was not created"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn state(&self) -> Value {
        let path = self.state_path();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let value: Value = serde_json::from_slice(&fs::read(&path).expect("read Native state"))
                .expect("parse Native state");
            if value["processes"][0]["native_control"].is_object() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "Native endpoint authority was not committed"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn down(&self) {
        let output = self.run(&[
            "stack",
            "down",
            "--environment",
            ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ]);
        assert_success(&output, "stack down");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.state_path_if_present().is_some() {
            let _ = self.run(&[
                "stack",
                "down",
                "--environment",
                ENVIRONMENT,
                "--yes",
                "--json",
                "--no-input",
            ]);
        }
    }
}

impl Fixture {
    fn state_path_if_present(&self) -> Option<PathBuf> {
        fn visit(path: &Path) -> Option<PathBuf> {
            for entry in fs::read_dir(path).ok()? {
                let path = entry.ok()?.path();
                if path.file_name().and_then(|name| name.to_str()) == Some("state.json")
                    && path
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|name| name.to_str())
                        == Some("stack")
                {
                    return Some(path);
                }
                if path.is_dir()
                    && let Some(found) = visit(&path)
                {
                    return Some(found);
                }
            }
            None
        }
        visit(&self.state_search_root())
    }
}

fn assert_success(output: &Output, operation: &str) {
    assert!(
        output.status.success(),
        "{operation} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn process_exists(pid: u64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    !matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

fn wait_for_native_phase(fixture: &Fixture, expected: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = fixture.state();
        if state["processes"][0]["native_control"]["phase"] == expected {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Native phase {expected}"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_process_absence(pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_exists(pid) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for process {pid} to exit"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_test_path(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for test barrier {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn direct_child_pids(parent: u64) -> Vec<u64> {
    let output = Command::new("pgrep")
        .args(["-P", &parent.to_string()])
        .output()
        .expect("inspect private supervisor children");
    if output.status.code() == Some(1) {
        return Vec::new();
    }
    assert_success(&output, "inspect private supervisor children");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().parse().expect("child pid"))
        .collect()
}

fn wait_for_logs_containing(fixture: &Fixture, expected: &str) -> Output {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let logs = fixture.run(&[
            "stack",
            "logs",
            "app",
            "--environment",
            ENVIRONMENT,
            "--tail",
            "20",
            "--json",
            "--no-input",
        ]);
        if logs.status.success() && String::from_utf8_lossy(&logs.stdout).contains(expected) {
            return logs;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Native logs containing {expected}: stdout={} stderr={}",
            String::from_utf8_lossy(&logs.stdout),
            String::from_utf8_lossy(&logs.stderr)
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn raw_endpoint(fixture: &Fixture) -> StdUnixStream {
    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = CWD_LOCK.lock().unwrap();
    let state_path = fixture.state_path();
    let state = fixture.state();
    let endpoint_name = state["processes"][0]["native_control"]["endpoint_name"]
        .as_str()
        .unwrap();
    let original = std::env::current_dir().unwrap();
    std::env::set_current_dir(state_path.parent().unwrap()).unwrap();
    let stream = StdUnixStream::connect(endpoint_name);
    std::env::set_current_dir(original).unwrap();
    stream.expect("connect raw private endpoint")
}

#[test]
fn native_initial_setup_failures_cleanup_exact_authority_and_retry() {
    const UP_ARGS: &[&str] = &[
        "stack",
        "up",
        "--environment",
        ENVIRONMENT,
        "--local",
        "app",
        "--detach",
        "--yes",
        "--json",
        "--no-input",
    ];
    for (stage, expected_children) in [
        ("initial_group_guard_spawn_failure", 1),
        ("initial_group_guard_identity_failure", 2),
        ("initial_drainer_attach_failure", 2),
        ("initial_record_write_failure", 2),
    ] {
        let fixture = Fixture::new_with_stage("while :; do sleep 1; done", Some(stage));
        let ready = fixture.root.path().join(format!(".{stage}.ready"));
        let release = fixture.root.path().join(format!(".{stage}.release"));
        let mut up = fixture.command();
        up.args(UP_ARGS)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let up = up.spawn().expect("spawn injected initial Native setup");
        wait_for_test_path(&ready);

        let state_path = fixture.state_path();
        let state: Value =
            serde_json::from_slice(&fs::read(&state_path).expect("read setup state"))
                .expect("parse setup state");
        let supervisor_pid = state["processes"][0]["supervisor_pid"]
            .as_u64()
            .expect("setup supervisor pid");
        let child_pids = direct_child_pids(supervisor_pid);
        assert_eq!(
            child_pids.len(),
            expected_children,
            "stage {stage} did not reach its intended owned-child boundary"
        );
        let endpoint = state_path.parent().unwrap().join("native-app.sock");
        assert!(endpoint.exists(), "stage {stage} did not bind its endpoint");

        fs::write(&release, b"release").expect("release injected setup failure");
        let output = up
            .wait_with_output()
            .expect("wait for injected setup failure");
        assert!(
            !output.status.success(),
            "stage {stage} unexpectedly succeeded"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("stack_state_invalid"),
            "stage {stage} returned a non-catalog error: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        wait_for_process_absence(supervisor_pid);
        for pid in child_pids {
            wait_for_process_absence(pid);
        }
        assert!(
            !endpoint.exists(),
            "stage {stage} retained its exact socket"
        );
        if state_path.exists() {
            let state: Value =
                serde_json::from_slice(&fs::read(&state_path).expect("read cleaned setup state"))
                    .expect("parse cleaned setup state");
            assert!(
                state["processes"].as_array().is_some_and(Vec::is_empty),
                "stage {stage} retained its supervisor journal entry"
            );
        }

        let retry = fixture.run_without_stage(UP_ARGS);
        assert_success(&retry, &format!("clean retry after {stage}"));
        fixture.down();
        assert!(
            !endpoint.exists(),
            "retry after {stage} retained its socket"
        );
    }
}

#[test]
fn native_reconnect_uses_distinct_built_repobox_processes() {
    let fixture = Fixture::new("printf 'boot:%s\\n' \"$TEST_SECRET\"; while :; do sleep 1; done");
    let state = fixture.start();
    let process = &state["processes"][0];
    let supervisor_pid = process["supervisor_pid"].as_u64().expect("supervisor pid");
    let workload_pid = process["workload_pid"].as_u64().expect("workload pid");
    assert_ne!(supervisor_pid, workload_pid);
    let endpoint = fixture
        .state_path()
        .parent()
        .unwrap()
        .join(process["native_control"]["endpoint_name"].as_str().unwrap());
    let endpoint_metadata = fs::symlink_metadata(endpoint).expect("inspect endpoint");
    assert_eq!(endpoint_metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        fs::symlink_metadata(fixture.state_path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        endpoint_metadata.ino(),
        process["native_control"]["socket_inode"]
    );

    let status = fixture.run(&[
        "stack",
        "status",
        "--environment",
        ENVIRONMENT,
        "--json",
        "--no-input",
    ]);
    assert_success(&status, "fresh stack status");
    let logs = wait_for_logs_containing(&fixture, "[REDACTED]");
    let text = String::from_utf8_lossy(&logs.stdout);
    assert!(text.contains("[REDACTED]"));
    assert!(!text.contains(SECRET));

    let mut follower = fixture.command();
    follower
        .args([
            "stack",
            "logs",
            "app",
            "--environment",
            ENVIRONMENT,
            "--follow",
            "--json",
            "--no-input",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut follower = follower.spawn().expect("spawn distinct follow client");
    let follower_stdout = follower.stdout.take().expect("capture follow output");
    let (follow_registered, registration) = std::sync::mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut line = String::new();
        let result = std::io::BufReader::new(follower_stdout).read_line(&mut line);
        let _ = follow_registered.send((result, line));
    });
    let (read, first_record) = registration
        .recv_timeout(Duration::from_secs(5))
        .expect("timed out waiting for follow registration");
    assert!(read.expect("read first follow record") > 0);
    assert!(first_record.contains("native_log"));
    let duplicate = fixture.run(&[
        "stack",
        "logs",
        "app",
        "--environment",
        ENVIRONMENT,
        "--follow",
        "--json",
        "--no-input",
    ]);
    assert_eq!(duplicate.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("stack_state_invalid"));
    follower.kill().expect("stop follow client");
    follower.wait().expect("reap follow client");
    reader.join().expect("join follow registration reader");

    let restarted = fixture.run(&[
        "stack",
        "restart",
        "app",
        "--environment",
        ENVIRONMENT,
        "--yes",
        "--json",
        "--no-input",
    ]);
    assert_success(&restarted, "fresh stack restart");
    let restarted_state = fixture.state();
    let replacement = restarted_state["processes"][0]["workload_pid"]
        .as_u64()
        .expect("replacement workload pid");
    let endpoint = fixture.state_path().parent().unwrap().join(
        restarted_state["processes"][0]["native_control"]["endpoint_name"]
            .as_str()
            .expect("Native endpoint name"),
    );
    assert_ne!(replacement, workload_pid);
    assert!(!process_exists(workload_pid));
    let shutdown_started = Instant::now();
    fixture.down();
    assert!(
        shutdown_started.elapsed() >= Duration::from_millis(4_500),
        "active Native shutdown skipped the full five-second graceful interval"
    );
    assert!(!process_exists(replacement));
    assert!(!process_exists(supervisor_pid));
    assert!(
        !endpoint.exists(),
        "stack down retained its Native endpoint"
    );
}

#[test]
fn native_restart_is_transaction_atomic_at_every_fsync_gate_boundary() {
    let mut cleanup = Vec::new();
    for stage in [
        "before_intent_fsync",
        "after_intent_fsync",
        "before_gated_spawn",
        "after_gated_spawn",
        "before_identity_verification",
        "after_identity_verification",
        "before_identity_fsync",
        "after_identity_fsync",
        "before_old_child_stop",
        "after_old_child_stop",
        "before_gate_release",
        "after_gate_release",
        "before_gate_handoff",
        "after_gate_handoff",
    ] {
        let fixture = Fixture::new_with_stage("while :; do sleep 1; done", Some(stage));
        let state = fixture.start();
        let initial_pid = state["processes"][0]["workload_pid"].as_u64().unwrap();
        let restarted = fixture.run(&[
            "stack",
            "restart",
            "app",
            "--environment",
            ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ]);
        assert!(
            !restarted.status.success(),
            "stage {stage} did not abandon the transaction"
        );
        assert!(
            String::from_utf8_lossy(&restarted.stderr).contains("stack_state_invalid"),
            "stage {stage} returned a non-catalog error"
        );
        let abandoned_phase = fixture.state()["processes"][0]["native_control"]["phase"]
            .as_str()
            .unwrap()
            .to_owned();
        let expected_phase = match stage {
            "before_intent_fsync" => "running",
            "after_intent_fsync"
            | "before_gated_spawn"
            | "after_gated_spawn"
            | "before_identity_verification"
            | "after_identity_verification"
            | "before_identity_fsync" => "restart_intent",
            _ => "restart_gated",
        };
        assert_eq!(
            abandoned_phase, expected_phase,
            "stage {stage} did not abandon at its durable boundary"
        );
        let status = fixture.run(&[
            "stack",
            "status",
            "--environment",
            ENVIRONMENT,
            "--json",
            "--no-input",
        ]);
        assert_success(&status, &format!("fresh recovery status after {stage}"));
        let state = fixture.state();
        assert_eq!(
            state["processes"][0]["native_control"]["phase"], "running",
            "stage {stage} was not recovered"
        );
        let current_pid = state["processes"][0]["workload_pid"].as_u64().unwrap();
        assert!(
            process_exists(current_pid),
            "stage {stage} lost the owned workload"
        );
        if current_pid != initial_pid {
            assert!(
                !process_exists(initial_pid),
                "stage {stage} left the old workload alive"
            );
        }
        cleanup.push((fixture, current_pid, stage));
    }

    // Every fixture is isolated, so exercise the same verified full-grace
    // teardown concurrently instead of serializing five seconds per boundary.
    thread::scope(|scope| {
        for (fixture, current_pid, stage) in cleanup {
            scope.spawn(move || {
                fixture.down();
                assert!(
                    !process_exists(current_pid),
                    "stage {stage} left a survivor after down"
                );
            });
        }
    });

    let terminal_race = Fixture::new_with_stage(
        "sleep 0.5; exit 0",
        Some("replacement_setup_failure_after_old_exit"),
    );
    terminal_race.start();
    let restart = terminal_race.run(&[
        "stack",
        "restart",
        "app",
        "--environment",
        ENVIRONMENT,
        "--yes",
        "--json",
        "--no-input",
    ]);
    assert_eq!(restart.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&restart.stderr).contains("stack_state_invalid"));
    assert_eq!(
        terminal_race.state()["processes"][0]["native_control"]["phase"],
        "exited",
        "an old workload exit racing replacement failure stranded restart intent"
    );
    let status = terminal_race.run(&[
        "stack",
        "status",
        "--environment",
        ENVIRONMENT,
        "--json",
        "--no-input",
    ]);
    assert_success(&status, "fresh status after restart terminal race");
    terminal_race.down();
}

#[test]
fn native_natural_exit_is_terminal_and_reconnectable() {
    let fixture = Fixture::new("printf 'terminal-line\\n'; exit 17");
    let state = fixture.start();
    let supervisor_pid = state["processes"][0]["supervisor_pid"].as_u64().unwrap();
    wait_for_native_phase(&fixture, "exited");
    let status = fixture.run(&[
        "stack",
        "status",
        "--environment",
        ENVIRONMENT,
        "--json",
        "--no-input",
    ]);
    assert_success(&status, "terminal fresh status");
    assert_eq!(
        fixture.state()["processes"][0]["native_control"]["phase"],
        "exited"
    );
    let logs = fixture.run(&[
        "stack",
        "logs",
        "app",
        "--environment",
        ENVIRONMENT,
        "--tail",
        "20",
        "--json",
        "--no-input",
    ]);
    assert_success(&logs, "terminal fresh tail");
    assert!(String::from_utf8_lossy(&logs.stdout).contains("terminal-line"));
    assert!(process_exists(supervisor_pid));
    let restarted = fixture.run(&[
        "stack",
        "restart",
        "app",
        "--environment",
        ENVIRONMENT,
        "--yes",
        "--json",
        "--no-input",
    ]);
    assert_success(&restarted, "terminal fresh restart");
    let restarted_state = wait_for_native_phase(&fixture, "exited");
    assert_eq!(
        restarted_state["processes"][0]["native_control"]["phase"],
        "exited"
    );
    assert!(
        restarted_state["processes"][0]["native_control"]["restart_generation"]
            .as_u64()
            .unwrap()
            > 0
    );
    fixture.down();

    let terminal_down = Fixture::new("printf 'down-terminal\\n'; exit 0");
    terminal_down.start();
    wait_for_native_phase(&terminal_down, "exited");
    terminal_down.down();

    let persistence_retry = Fixture::new("sleep 0.25; printf 'retry-terminal\\n'; exit 0");
    let running = persistence_retry.start();
    let workload_pid = running["processes"][0]["workload_pid"].as_u64().unwrap();
    let state_path = persistence_retry.state_path();
    let state_directory = state_path.parent().unwrap();
    fs::set_permissions(state_directory, fs::Permissions::from_mode(0o500))
        .expect("make terminal journal temporarily unwritable");
    wait_for_process_absence(workload_pid);
    let blocked_state: Value =
        serde_json::from_slice(&fs::read(&state_path).expect("read blocked terminal state"))
            .expect("parse blocked terminal state");
    fs::set_permissions(state_directory, fs::Permissions::from_mode(0o700))
        .expect("restore terminal journal permissions");
    assert_eq!(
        blocked_state["processes"][0]["native_control"]["phase"], "running",
        "terminal state changed despite the injected journal write failure"
    );
    assert!(
        !process_exists(workload_pid),
        "natural-exit fixture remained live during persistence failure"
    );
    let retry_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let retried_state: Value =
            serde_json::from_slice(&fs::read(&state_path).expect("read retried terminal state"))
                .expect("parse retried terminal state");
        if retried_state["processes"][0]["native_control"]["phase"] == "exited" {
            break;
        }
        assert!(
            Instant::now() < retry_deadline,
            "cached terminal status was not retried after permissions recovered"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let retried = persistence_retry.run(&[
        "stack",
        "status",
        "--environment",
        ENVIRONMENT,
        "--json",
        "--no-input",
    ]);
    assert_success(&retried, "terminal persistence retry");
    assert_eq!(
        persistence_retry.state()["processes"][0]["native_control"]["phase"],
        "exited",
        "cached terminal status was not persisted after permissions recovered"
    );
    persistence_retry.down();
}

#[test]
fn native_stream_limits_drain_over_pipe_capacity_and_redact_split_secrets() {
    let command = "i=0; while [ $i -lt 20000 ]; do printf x; i=$((i+1)); done; printf '\\n'; printf 'native-reconnect-'; sleep 0.05; printf 'secret-sentinel\\n'; j=0; while [ $j -lt 10 ]; do i=0; while [ $i -lt 8000 ]; do printf y; i=$((i+1)); done; printf '\\n'; j=$((j+1)); done; sleep 2";
    let fixture = Fixture::new(command);
    fixture.start();
    let retention_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = fixture.run(&[
            "stack",
            "status",
            "--environment",
            ENVIRONMENT,
            "--json",
            "--no-input",
        ]);
        assert_success(&status, "bounded retention status");
        let state = fixture.state();
        if state["processes"][0]["native_control"]["retention"]["truncated_records"]
            .as_u64()
            .is_some_and(|count| count > 0)
        {
            break;
        }
        assert!(
            Instant::now() < retention_deadline,
            "timed out waiting for bounded log retention"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let logs = fixture.run(&[
        "stack",
        "logs",
        "app",
        "--environment",
        ENVIRONMENT,
        "--tail",
        "20",
        "--json",
        "--no-input",
    ]);
    assert_success(&logs, "bounded stream tail");
    let text = String::from_utf8_lossy(&logs.stdout);
    assert!(!text.contains(SECRET));
    let state_text = fs::read_to_string(fixture.state_path()).unwrap();
    assert!(!state_text.contains(SECRET));
    assert!(!state_text.contains("terminal-line"));
    assert!(!state_text.contains("retained_bytes"));
    let state = fixture.state();
    assert!(
        state["processes"][0]["native_control"]["retention"]["truncated_records"]
            .as_u64()
            .unwrap()
            > 0
    );

    let oversized_tail = fixture.run(&[
        "stack",
        "logs",
        "app",
        "--environment",
        ENVIRONMENT,
        "--tail",
        "999999",
        "--json",
        "--no-input",
    ]);
    assert_eq!(oversized_tail.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&oversized_tail.stderr).contains("stack_state_invalid"));

    let mut over_frame = raw_endpoint(&fixture);
    over_frame
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    over_frame
        .write_all(&vec![b'x'; 64 * 1024 + 1])
        .expect("send over-frame request");
    let mut byte = [0_u8; 1];
    assert_eq!(over_frame.read(&mut byte).unwrap_or(0), 0);

    let mut idle = raw_endpoint(&fixture);
    idle.set_read_timeout(Some(Duration::from_secs(7))).unwrap();
    assert_eq!(idle.read(&mut byte).unwrap_or(0), 0);

    let mut stalled = Vec::new();
    for _ in 0..8 {
        stalled.push(raw_endpoint(&fixture));
    }
    thread::sleep(Duration::from_millis(50));
    let mut refused = raw_endpoint(&fixture);
    refused
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(refused.read(&mut byte).unwrap_or(0), 0);
    drop(refused);
    drop(stalled);
    thread::sleep(Duration::from_millis(50));
    fixture.down();
}
