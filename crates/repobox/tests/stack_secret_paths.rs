#![cfg(unix)]

//! Hermetic real-dispatch coverage for ordered backend secret paths.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};
use repobox_core::workspace::{SecretSource, WorkspaceConfig};
use serde_json::Value;

const ENVIRONMENT: &str = "feature/p1b11";
const LATER_FAILURE_SECRET: &str = "later-source-secret-must-not-leak";

struct Fixture {
    cancel_release: fs::File,
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new(source: &str, backend: &str, scenario: &str) -> Self {
        let directory = tempfile::tempdir().expect("create fixture");
        fs::create_dir_all(directory.path().join("bin")).unwrap();
        fs::create_dir_all(directory.path().join(".git")).unwrap();
        let release_path = directory.path().join("shared-cancel-release");
        mkfifo(&release_path, Mode::S_IRUSR | Mode::S_IWUSR).expect("create cancel barrier");
        let cancel_release = OpenOptions::new()
            .read(true)
            .write(true)
            .open(release_path)
            .expect("hold cancel barrier open");
        fs::write(
            directory.path().join(".git/HEAD"),
            format!("ref: refs/heads/{ENVIRONMENT}\n"),
        )
        .unwrap();
        fs::write(directory.path().join("scenario"), scenario).unwrap();
        fs::write(
            directory.path().join("repobox.workspace.yml"),
            manifest(source, backend),
        )
        .unwrap();
        executable(
            &directory.path().join("bin/git"),
            r#"#!/bin/sh
printf 'git %s\n' "$*" >> git-calls.log
exit 97
"#,
        );
        executable(
            &directory.path().join("bin/infisical"),
            &format!(
                r#"#!/bin/sh
path=''
for argument in "$@"; do
  case "$argument" in --path=*) path=${{argument#--path=}} ;; esac
done
printf '%s\n' "$path" >> source-calls.log
scenario=$(cat scenario)
case "$scenario:$path" in
  success:/shared|cancel:/shared) printf 'SHARED_REQUIRED=shared-value\0OVERRIDE=old-value\0' ;;
  cancel_after_shared:/shared)
    printf 'SHARED_REQUIRED=shared-value\0OVERRIDE=old-value\0'
    : > shared-cancel-output-ready
    : > shared-cancel-barrier
    IFS= read -r _ < shared-cancel-release
    ;;
  success:/api) printf 'API_REQUIRED=api-value\0OVERRIDE=new-value\0' ;;
  success:/frontend) printf 'FRONTEND_UNCHANGED=frontend-value\0' ;;
  success:/repobox) printf 'TOOLING_UNCHANGED=tooling-value\0' ;;
  partial:/shared) printf 'SHARED_REQUIRED=\0PARTIAL_VALUE=private-partial-value\0' ;;
  conflict:/shared) printf 'SHARED_REQUIRED=shared-value\0CONFLICT=first-value\0' ;;
  conflict:/api) printf 'API_REQUIRED=api-value\0CONFLICT=second-value\0' ;;
  later_failure:/shared) printf 'SHARED_REQUIRED=shared-value\0' ;;
  later_failure:/api) printf '{LATER_FAILURE_SECRET}' >&2; exit 42 ;;
  cancel:/api)
    (trap '' TERM INT; while :; do sleep 1; done) &
    printf '%s\n' "$!" > source-child.pid
    wait
    ;;
  railway:/repobox) printf 'TOOLING_UNCHANGED=tooling-value\0' ;;
  *) printf 'unexpected source path %s for %s\n' "$path" "$scenario" >&2; exit 43 ;;
esac
"#
            ),
        );
        executable(
            &directory.path().join("bin/railway"),
            r#"#!/bin/sh
service=''
previous=''
for argument in "$@"; do
  if [ "$previous" = '-s' ]; then service=$argument; fi
  previous=$argument
done
printf 'railway:%s\n' "$service" >> source-calls.log
case "$service" in
  api) printf '{"API_REQUIRED":"railway-api"}' ;;
  web) printf '{"FRONTEND_UNCHANGED":"railway-web"}' ;;
  *) exit 44 ;;
esac
"#,
        );
        Self {
            cancel_release,
            directory,
        }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("repobox").expect("repobox binary");
        let path = format!(
            "{}:{}",
            self.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        command
            .current_dir(self.path())
            .env("PATH", path)
            .env("HOME", self.path().join("home"))
            .env("XDG_CONFIG_HOME", self.path().join("xdg/config"))
            .env("XDG_STATE_HOME", self.path().join("xdg/state"))
            .env("XDG_CACHE_HOME", self.path().join("xdg/cache"))
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            .env_remove("REPOBOX_ENV")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_BRANCH")
            .env_remove("INFISICAL_VAULT_FILE_PASSPHRASE");
        command
    }

    fn std_command(&self) -> std::process::Command {
        let binary = assert_cmd::cargo::cargo_bin!("repobox");
        let path = format!(
            "{}:{}",
            self.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = std::process::Command::new(binary);
        command
            .current_dir(self.path())
            .env("PATH", path)
            .env("HOME", self.path().join("home"))
            .env("XDG_CONFIG_HOME", self.path().join("xdg/config"))
            .env("XDG_STATE_HOME", self.path().join("xdg/state"))
            .env("XDG_CACHE_HOME", self.path().join("xdg/cache"))
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            .env_remove("REPOBOX_ENV")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_BRANCH");
        command
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.path().join("source-calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn launched(&self) -> bool {
        self.path().join("workload-calls.log").exists()
    }

    fn wait_for_path(&self, name: &str, description: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.path().join(name).exists() {
            assert!(Instant::now() < deadline, "{description}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn release_shared_cancel_shim(&mut self) {
        self.cancel_release
            .write_all(b"release\n")
            .expect("release shared cancellation shim");
    }
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn manifest(source: &str, backend: &str) -> String {
    format!(
        r#"version: 1
workspace: {{ id: 018f2c9a-0000-7000-8000-000000000000, name: demo }}
members:
  - {{ name: backend, repo: org/repo, path: ., git: {{ base_branch: main }} }}
data: {{ base_environment: preprod }}
bindings:
  api:
    member: backend
    role: http
    local:
      exec: [/bin/sh, -c, "printf launched >> workload-calls.log; trap 'exit 0' TERM INT; while :; do sleep 1; done"]
state: {{}}
secrets:
  source: {source}
  paths:
    backend: {backend}
    frontend: /frontend
    tooling: /repobox
  generated_stable: []
  overrides: {{}}
"#
    )
}

fn ordered_backend() -> &'static str {
    "[{ path: /shared, required_keys: [SHARED_REQUIRED], allow_overrides: [] }, { path: /api, required_keys: [API_REQUIRED], allow_overrides: [OVERRIDE] }, { path: /empty-declaration, required_keys: [], allow_overrides: [] }]"
}

fn two_path_backend() -> &'static str {
    "[{ path: /shared, required_keys: [SHARED_REQUIRED], allow_overrides: [] }, { path: /api, required_keys: [API_REQUIRED], allow_overrides: [] }]"
}

fn override_backend() -> &'static str {
    "[{ path: /shared, required_keys: [SHARED_REQUIRED], allow_overrides: [] }, { path: /api, required_keys: [API_REQUIRED], allow_overrides: [OVERRIDE] }]"
}

fn run_up(fixture: &Fixture) -> std::process::Output {
    fixture
        .command()
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "api",
            "--yes",
            "--detach",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run stack up")
}

fn stop_stack(fixture: &Fixture) {
    let output = fixture
        .command()
        .args([
            "stack",
            "down",
            "--environment",
            ENVIRONMENT,
            "--yes",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("stop fixture stack");
    assert!(output.status.success(), "{}", rendered(&output));
}

fn rendered(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn json_events(output: &std::process::Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn assert_no_persisted_text(root: &Path, forbidden: &str) {
    fn visit(path: &Path, forbidden: &str) {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return;
        };
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                visit(&entry.unwrap().path(), forbidden);
            }
        } else if metadata.is_file()
            && let Ok(bytes) = fs::read(path)
        {
            assert!(
                !String::from_utf8_lossy(&bytes).contains(forbidden),
                "forbidden text persisted at {}",
                path.display()
            );
        }
    }
    visit(root, forbidden);
}

#[test]
fn ordered_backend_paths_merge_with_required_keys_override_and_provenance() {
    let fixture = Fixture::new("infisical", override_backend(), "success");
    let output = run_up(&fixture);
    assert!(output.status.success(), "{}", rendered(&output));
    assert_eq!(
        fixture.calls(),
        ["/shared", "/api", "/frontend", "/repobox"]
    );
    fixture.wait_for_path(
        "workload-calls.log",
        "the merged plan did not launch a workload",
    );
    let events = json_events(&output);
    let plan = events
        .iter()
        .find(|event| event["event"] == "plan")
        .expect("resolved plan event");
    let assignments = plan["data"]["environment_variables"].as_array().unwrap();
    let source = |name: &str| {
        assignments
            .iter()
            .find(|assignment| assignment["name"] == name)
            .and_then(|assignment| assignment["source"].as_str())
            .unwrap()
    };
    assert_eq!(source("SHARED_REQUIRED"), "infisical:/shared");
    assert_eq!(source("API_REQUIRED"), "infisical:/api");
    assert_eq!(source("OVERRIDE"), "infisical:/api");
    assert_eq!(source("FRONTEND_UNCHANGED"), "base");
    assert!(!rendered(&output).contains("shared-value"));
    assert!(!rendered(&output).contains("new-value"));
    stop_stack(&fixture);
}

#[test]
fn ordered_backend_paths_reject_invalid_partial_or_ambiguous_input_before_fetch_or_launch() {
    for backend in [
        "[]",
        "[{ path: relative, required_keys: [], allow_overrides: [] }]",
        "[{ path: /../escape, required_keys: [], allow_overrides: [] }]",
        "[{ path: /api?token=value, required_keys: [], allow_overrides: [] }]",
        "[{ path: /api#fragment, required_keys: [], allow_overrides: [] }]",
        "[{ path: /user@host, required_keys: [], allow_overrides: [] }]",
        "[{ path: \"/api\\u0001\", required_keys: [], allow_overrides: [] }]",
        "[{ path: /shared, required_keys: [BAD-NAME], allow_overrides: [] }]",
        "[{ path: /shared, required_keys: [INFISICAL_VAULT_FILE_PASSPHRASE], allow_overrides: [] }]",
        "[{ path: /shared, required_keys: [], allow_overrides: [] }, { path: /api, required_keys: [], allow_overrides: [INFISICAL_VAULT_FILE_PASSPHRASE] }]",
        "[{ path: /shared, required_keys: [], allow_overrides: [OVERRIDE] }]",
        "[{ path: /shared, required_keys: [], allow_overrides: [] }, { path: /shared, required_keys: [], allow_overrides: [] }]",
        "[{ path: /shared, required_keys: [], allow_overrides: [], unexpected: true }]",
    ] {
        let fixture = Fixture::new("infisical", backend, "success");
        let output = run_up(&fixture);
        assert!(
            !output.status.success(),
            "invalid manifest passed: {backend}"
        );
        assert!(fixture.calls().is_empty(), "source reached for {backend}");
        assert!(!fixture.launched());
        let text = rendered(&output);
        for sensitive in [
            "token=value",
            "fragment",
            "user@host",
            "INFISICAL_VAULT_FILE_PASSPHRASE",
        ] {
            if backend.contains(sensitive) {
                assert!(
                    !text.contains(sensitive),
                    "malformed descriptor detail leaked through diagnostics"
                );
            }
        }
    }

    let reserved_override = Fixture::new("infisical", "/api", "success");
    let manifest_path = reserved_override.path().join("repobox.workspace.yml");
    let manifest = fs::read_to_string(&manifest_path).unwrap().replace(
        "overrides: {}",
        "overrides: { INFISICAL_VAULT_FILE_PASSPHRASE: forbidden }",
    );
    fs::write(&manifest_path, manifest).unwrap();
    let output = run_up(&reserved_override);
    assert!(!output.status.success());
    assert!(reserved_override.calls().is_empty());
    assert!(!reserved_override.launched());
    assert!(!rendered(&output).contains("INFISICAL_VAULT_FILE_PASSPHRASE"));

    let partial = Fixture::new("infisical", two_path_backend(), "partial");
    let output = run_up(&partial);
    assert!(!output.status.success());
    let text = rendered(&output);
    assert!(text.contains("SHARED_REQUIRED"));
    assert!(!text.contains("private-partial-value"));
    assert_eq!(partial.calls(), ["/shared"]);
    assert!(!partial.launched());

    let conflict = Fixture::new("infisical", two_path_backend(), "conflict");
    let output = run_up(&conflict);
    assert!(!output.status.success());
    assert!(rendered(&output).contains("CONFLICT"));
    assert_eq!(conflict.calls(), ["/shared", "/api"]);
    assert!(!conflict.launched());
}

#[test]
fn ordered_backend_paths_cancel_after_first_fetch_without_later_call_or_launch() {
    let mut fixture = Fixture::new("infisical", two_path_backend(), "cancel_after_shared");
    let mut child = fixture
        .std_command()
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "api",
            "--yes",
            "--detach",
            "--json",
            "--no-input",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn first-source cancellation stack up");
    fixture.wait_for_path(
        "shared-cancel-output-ready",
        "first source did not produce its required output",
    );
    fixture.wait_for_path(
        "shared-cancel-barrier",
        "first source did not reach its cancellation barrier",
    );
    kill(
        Pid::from_raw(child.id().try_into().expect("repobox pid fits i32")),
        Signal::SIGINT,
    )
    .expect("interrupt exact repobox child");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .expect("poll exact repobox child after cancellation")
        {
            break status;
        }
        if Instant::now() >= deadline {
            fixture.release_shared_cancel_shim();
            let kill_result = child.kill();
            let reap_result = child.wait();
            panic!(
                "repobox did not cancel and reap the blocked first-source shim before the deadline; exact-child kill={kill_result:?}, reap={reap_result:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = child
        .wait_with_output()
        .expect("collect exact repobox child cancellation output");
    assert_eq!(output.status, status);
    assert!(!output.status.success());
    let cancellation = String::from_utf8_lossy(&output.stderr)
        .lines()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .expect("structured cancellation result");
    assert_eq!(cancellation["error"]["code"], "operation_interrupted");
    assert_eq!(fixture.calls(), ["/shared"]);
    assert!(!fixture.launched());
}

#[test]
fn ordered_backend_paths_in_flight_cancellation_kills_source_process_tree() {
    let fixture = Fixture::new("infisical", two_path_backend(), "cancel");
    let child = fixture
        .std_command()
        .args([
            "stack",
            "up",
            "--environment",
            ENVIRONMENT,
            "--local",
            "api",
            "--yes",
            "--json",
            "--no-input",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn cancellable stack up");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.path().join("source-child.pid").exists() {
        assert!(Instant::now() < deadline, "second source was never reached");
        std::thread::sleep(Duration::from_millis(20));
    }
    let source_pid: i32 = fs::read_to_string(fixture.path().join("source-child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    kill(
        Pid::from_raw(child.id().try_into().unwrap()),
        Signal::SIGINT,
    )
    .unwrap();
    let output = child.wait_with_output().expect("wait for cancellation");
    assert!(!output.status.success());
    assert_eq!(fixture.calls(), ["/shared", "/api"]);
    assert!(!fixture.launched());
    let cleanup_deadline = Instant::now() + Duration::from_secs(5);
    while kill(Pid::from_raw(source_pid), None).is_ok() {
        assert!(
            Instant::now() < cleanup_deadline,
            "cancelled source descendant {source_pid} survived"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn ordered_backend_paths_failures_are_redacted_and_launch_nothing() {
    let fixture = Fixture::new("infisical", two_path_backend(), "later_failure");
    let output = run_up(&fixture);
    assert!(!output.status.success());
    assert_eq!(fixture.calls(), ["/shared", "/api"]);
    assert!(!fixture.launched());
    assert!(!rendered(&output).contains(LATER_FAILURE_SECRET));
    assert_no_persisted_text(&fixture.path().join("xdg"), LATER_FAILURE_SECRET);
}

#[test]
fn ordered_backend_paths_dry_run_is_descriptor_only_and_offline() {
    let fixture = Fixture::new("infisical", ordered_backend(), "success");
    let output = fixture
        .command()
        .args([
            "stack",
            "up",
            "--local",
            "api",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run offline dry-run");
    assert!(output.status.success(), "{}", rendered(&output));
    assert!(fixture.calls().is_empty());
    assert!(!fixture.path().join("git-calls.log").exists());
    assert!(!fixture.launched());
    let events = json_events(&output);
    let descriptors = events
        .iter()
        .find(|event| event["event"] == "secret_sources")
        .expect("ordered descriptor event");
    assert_eq!(
        descriptors["data"],
        serde_json::json!([
            {
                "source": "infisical:/shared",
                "required_keys": ["SHARED_REQUIRED"],
                "allow_overrides": []
            },
            {
                "source": "infisical:/api",
                "required_keys": ["API_REQUIRED"],
                "allow_overrides": ["OVERRIDE"]
            },
            {
                "source": "infisical:/empty-declaration",
                "required_keys": [],
                "allow_overrides": []
            }
        ])
    );
    let text = rendered(&output);
    assert!(!text.contains("shared-value"));
    assert!(!text.contains("api-value"));
    assert!(!fixture.path().join("xdg/state").exists());

    fs::write(
        fixture.path().join(".git/HEAD"),
        "abcdef0123456789abcdef0123456789abcdef01\n",
    )
    .unwrap();
    let detached = fixture
        .command()
        .args([
            "stack",
            "up",
            "--local",
            "api",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run detached offline dry-run");
    assert!(detached.status.success(), "{}", rendered(&detached));
    let detached_plan = json_events(&detached)
        .into_iter()
        .find(|event| event["event"] == "plan")
        .expect("detached plan event");
    assert_eq!(
        detached_plan["data"]["environment"],
        "detached-abcdef012345"
    );
    assert!(!fixture.path().join("git-calls.log").exists());
    assert!(fixture.calls().is_empty());
}

#[test]
fn railway_backend_preserves_single_fetch_and_rejects_ordered_composition() {
    let fixture = Fixture::new("railway", "/ignored-by-railway", "railway");
    let output = run_up(&fixture);
    assert!(output.status.success(), "{}", rendered(&output));
    assert_eq!(fixture.calls(), ["railway:api", "railway:web", "/repobox"]);
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|call| call.as_str() == "railway:api")
            .count(),
        1
    );
    fixture.wait_for_path(
        "workload-calls.log",
        "the Railway plan did not launch a workload",
    );
    let events = json_events(&output);
    let plan = events
        .iter()
        .find(|event| event["event"] == "plan")
        .expect("Railway plan event");
    let api = plan["data"]["environment_variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|assignment| assignment["name"] == "API_REQUIRED")
        .expect("Railway backend assignment");
    assert_eq!(api["source"], "railway:api");
    stop_stack(&fixture);

    let ordered = Fixture::new("railway", two_path_backend(), "railway");
    let output = run_up(&ordered);
    assert!(!output.status.success());
    assert!(ordered.calls().is_empty());
    assert!(!ordered.launched());

    let config = WorkspaceConfig::from_yaml(&manifest("railway", "/ignored-by-railway")).unwrap();
    assert_eq!(config.secrets.source, SecretSource::Railway);
}
