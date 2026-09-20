#![cfg(unix)]

//! `stack up` must refuse a manifest member that was never cloned, before it
//! spends anything.
//!
//! platform#262: the Neura manifest declares a `frontend` member at
//! `../neura-frontend`. With that sibling absent, `stack up --hosted modal
//! --dry-run --json` exited 0 with `readiness: "not_checked"` and no warning,
//! while the real launch died at `hosted_sidecar_failed` — `FileNotFoundError:
//! local dir <repo>/../neura-frontend does not exist` — *after* the sandbox
//! had been created and billed.
//!
//! So "it refuses" is only half the contract. Each test here also proves the
//! refusal came first: the hosted cases assert the stub sidecar was never
//! invoked at all (no `reserve`, no `create`), and the local case asserts a
//! `docker` on `PATH` was never called. Both stubs record every invocation, so
//! the assertion is on evidence rather than on the absence of an event.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

const ENVIRONMENT: &str = "feature/members";

/// A manifest whose only member is the checkout itself (`path: .`), which
/// always exists. Tests that need a missing member add one.
const MANIFEST: &str = r#"version: 1
workspace:
  id: 0a6d2cb9-23ea-4b7f-a74f-70855a32e683
  name: member-paths
members:
  - { name: backend, repo: abhirupghosh/member-paths, path: ., git: { base_branch: main } }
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
    local: { image: "pgvector/pgvector:pg18", host_port: 16432, container_port: 5432, command: [postgres] }
    env: { DATABASE_URL: pooled }
secrets:
  source: infisical
  paths: { backend: /api, frontend: /frontend, tooling: /repobox }
  generated_stable: []
  overrides: {}
"#;

/// The member the issue is about: a sibling checkout, declared with a `..`
/// path, whose repository is named so the refusal can say what to clone.
const MISSING_MEMBER: &str = "  - { name: frontend, repo: abhirupghosh/member-paths-frontend, path: ../member-paths-frontend, git: { base_branch: main } }\n";

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("member fixture");
        let root = directory.path().join("checkout");
        fs::create_dir_all(&root).unwrap();
        let init = std::process::Command::new("git")
            .current_dir(&root)
            .args(["init", "-q", "-b", ENVIRONMENT, "."])
            .status()
            .expect("git init");
        assert!(init.success(), "git init failed for the member fixture");
        fs::write(root.join("repobox.workspace.yml"), MANIFEST).unwrap();
        // The hosted path refuses without the certified entrypoint, and this
        // suite needs to prove *which* refusal comes first.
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
        fixture.write_stub_sidecar();
        fixture.write_stub_docker();
        fixture
    }

    fn root(&self) -> PathBuf {
        self.directory.path().join("checkout")
    }

    /// Declare a `frontend` member whose sibling checkout does not exist.
    fn declare_missing_member(&self) {
        fs::write(
            self.root().join("repobox.workspace.yml"),
            MANIFEST.replace("data:\n", &format!("{MISSING_MEMBER}data:\n")),
        )
        .unwrap();
    }

    /// Declare the same member and actually create its checkout.
    fn declare_present_member(&self) {
        self.declare_missing_member();
        fs::create_dir_all(self.directory.path().join("member-paths-frontend")).unwrap();
    }

    fn sidecar_calls(&self) -> Vec<String> {
        read_log(&self.directory.path().join("sidecar-calls.log"))
    }

    fn docker_calls(&self) -> Vec<String> {
        read_log(&self.directory.path().join("docker-calls.log"))
    }

    /// A sidecar that records every verb it is asked for before answering, so
    /// "the refusal came before the sandbox" is provable rather than inferred.
    fn write_stub_sidecar(&self) {
        let log = self.directory.path().join("sidecar-calls.log");
        executable(
            &self.directory.path().join("stub-sidecar"),
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$1" >> "{log}"
cat >/dev/null
case "$1" in
  reserve) printf '{{"ok":true,"verb":"reserve"}}\n' ;;
  create) printf '{{"ok":true,"verb":"create","sandbox_id":"sb-member","sandbox_name":"rbx-member","cache_hit":false,"db_mode":"postgres","stack":"full","tunnels":{{"8080":"https://127.0.0.1:9","9000":"https://127.0.0.1:9/minio"}}}}\n' ;;
  terminate) printf '{{"ok":true,"verb":"terminate","sandbox_id":"sb-member"}}\n' ;;
  *) printf '{{"ok":false,"error":"unsupported stub verb"}}\n'; exit 1 ;;
esac
"#,
                log = log.display()
            ),
        );
    }

    /// A `docker` on `PATH` that records its argv and then fails. The local
    /// path must never reach it, so any line in this log is the bug.
    fn write_stub_docker(&self) {
        let log = self.directory.path().join("docker-calls.log");
        let bin = self.directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        executable(
            &bin.join("docker"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 1\n",
                log.display()
            ),
        );
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("repobox").expect("repobox binary");
        command
            .current_dir(self.root())
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.directory.path().join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", self.directory.path().join(".test-home"))
            .env(
                "XDG_CONFIG_HOME",
                self.directory.path().join(".test-xdg/config"),
            )
            .env(
                "XDG_STATE_HOME",
                self.directory.path().join(".test-xdg/state"),
            )
            .env(
                "XDG_CACHE_HOME",
                self.directory.path().join(".test-xdg/cache"),
            )
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            // A regression here does not just fail — it launches. Without the
            // refusal the hosted case reaches the readiness gate and sits on
            // the shipped 45-minute cold-boot budget, which would wedge CI
            // rather than report. One second is enough for a test that must
            // never get this far.
            .env("REPOBOX_HOSTED_READY_TIMEOUT_SECONDS", "1")
            .env("REPOBOX_HOSTED_READY_INTERVAL_MILLIS", "50")
            .env(
                "REPOBOX_MODAL_SIDECAR",
                self.directory.path().join("stub-sidecar"),
            )
            .env(
                "REPOBOX_MODAL_SECRET_BUNDLE_FILE",
                self.root().join("secret-bundle.json"),
            )
            .env_remove("NEURA_MODAL_FRONTEND_ROOT")
            .env_remove("REPOBOX_ENV")
            .env_remove("REPOBOX_LOCAL")
            .env_remove("REPOBOX_SHARED")
            .env_remove("REPOBOX_BRANCH")
            .env_remove("REPOBOX_OFF");
        command
    }

    fn up(&self, extra: &[&str]) -> std::process::Output {
        let mut command = self.command();
        command.args(["stack", "up"]).args(extra);
        command
            .args(["--yes", "--json", "--no-input"])
            .output()
            .expect("run stack up")
    }
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn read_log(path: &Path) -> Vec<String> {
    fs::read_to_string(path).map_or_else(
        |_| Vec::new(),
        |raw| {
            raw.lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .collect()
        },
    )
}

fn error_envelope(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stderr).unwrap_or_else(|_| {
        panic!(
            "expected a JSON error envelope on stderr, got:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn stream(output: &std::process::Output) -> Vec<Value> {
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .map(|value| value.expect("JSON stdout value"))
        .collect()
}

/// Every refusal on this path carries the same identity, so assert it once.
fn assert_member_refusal(output: &std::process::Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(2),
        "a manifest that names a checkout nobody has is a usage error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let error = error_envelope(output);
    assert_eq!(error["error"]["code"], "workspace_member_missing");
    assert_eq!(error["error"]["kind"], "usage");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("frontend") && message.contains("../member-paths-frontend"),
        "the message must name the member and the path it declared: {message}"
    );
    assert!(
        message.contains("member-paths-frontend") && message.contains('/'),
        "and the absolute path it resolved to: {message}"
    );
    let suggestion = error["error"]["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("abhirupghosh/member-paths-frontend"),
        "the suggestion must name the repository to clone: {suggestion}"
    );
    assert!(
        suggestion.contains("repobox.workspace.yml"),
        "and the other way out, correcting the manifest: {suggestion}"
    );
    error
}

/// The headline: a dry run that says nothing cannot be the preflight the
/// adoption doc points agents at.
#[test]
fn a_dry_run_refuses_a_member_checkout_that_does_not_exist() {
    let fixture = Fixture::new();
    fixture.declare_missing_member();

    let output = fixture.up(&["--runtime", "modal", "--local", "postgres", "--dry-run"]);

    assert_member_refusal(&output);
    assert!(
        stream(&output)
            .iter()
            .all(|envelope| envelope["event"] != "plan"),
        "a plan that previews a launch which cannot succeed is worse than no plan"
    );
}

/// The billed half of the issue: at v0.3.0 this reached the sidecar, created a
/// sandbox, and only then died with `FileNotFoundError`.
#[test]
fn a_hosted_launch_refuses_before_it_creates_a_sandbox() {
    let fixture = Fixture::new();
    fixture.declare_missing_member();

    let output = fixture.up(&["--runtime", "modal", "--local", "postgres"]);

    assert_member_refusal(&output);
    let stream = stream(&output);
    assert!(
        stream
            .iter()
            .all(|envelope| envelope["event"] != "hosted_runtime"),
        "no sandbox may be announced: {stream:?}"
    );
    assert!(
        fixture.sidecar_calls().is_empty(),
        "the sidecar must never be invoked — not even `reserve` — but saw {:?}",
        fixture.sidecar_calls()
    );
}

/// The local path has no member validation of its own, so it needs the same
/// refusal — and it must land before Docker is touched.
#[test]
fn a_local_launch_refuses_before_it_touches_docker() {
    let fixture = Fixture::new();
    fixture.declare_missing_member();

    let output = fixture.up(&["--local", "postgres"]);

    assert_member_refusal(&output);
    assert!(
        fixture.docker_calls().is_empty(),
        "no Compose work may happen before the refusal, but docker was called with {:?}",
        fixture.docker_calls()
    );
}

/// A member whose checkout is present is not this check's business. The
/// refusal has to be about the missing directory, not about declaring a
/// member with a `..` path at all — `../neura-frontend` is the shape the
/// real manifest ships.
#[test]
fn a_member_whose_checkout_exists_is_not_refused() {
    let fixture = Fixture::new();
    fixture.declare_present_member();

    let output = fixture.up(&["--runtime", "modal", "--local", "postgres", "--dry-run"]);

    assert!(
        output.status.success(),
        "a sibling checkout that exists must plan normally: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stream(&output)
            .iter()
            .any(|envelope| envelope["event"] == "plan"),
        "the dry run still produces its plan"
    );
}

/// The single-member manifest every other suite uses (`path: .`) must be
/// untouched by this check, or the fix would refuse every workspace.
#[test]
fn a_manifest_whose_only_member_is_the_checkout_is_untouched() {
    let fixture = Fixture::new();

    let output = fixture.up(&["--runtime", "modal", "--local", "postgres", "--dry-run"]);

    assert!(
        output.status.success(),
        "`path: .` always exists: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A `..` that follows a symlink means "the parent of the link's *target*",
/// which is not what folding the text would say.
///
/// The workspace holds `link -> elsewhere`, and the member declares
/// `link/../frontend`. The OS resolves that to `elsewhere/../frontend`, which
/// exists — so the launch must be allowed. Folding the text instead would look
/// at `<workspace>/frontend`, find nothing, and refuse a workspace that is
/// perfectly well set up. (The mirror image is worse in a quieter way: folding
/// could find some *other* directory that happens to exist and let the launch
/// through to fail later at the real path, which is the bug this whole check
/// exists to prevent.)
#[test]
fn a_parent_segment_after_a_symlink_is_resolved_by_the_filesystem() {
    let fixture = Fixture::new();
    let outside = fixture.directory.path().join("outside");
    fs::create_dir_all(outside.join("elsewhere")).unwrap();
    // `link/../frontend` resolves to `outside/frontend`, which exists.
    fs::create_dir_all(outside.join("frontend")).unwrap();
    symlink(outside.join("elsewhere"), fixture.root().join("link")).unwrap();
    fs::write(
        fixture.root().join("repobox.workspace.yml"),
        MANIFEST.replace(
            "data:\n",
            "  - { name: frontend, repo: abhirupghosh/f, path: link/../frontend, git: { base_branch: main } }\ndata:\n",
        ),
    )
    .unwrap();

    let output = fixture.up(&["--runtime", "modal", "--local", "postgres", "--dry-run"]);

    assert!(
        output.status.success(),
        "the filesystem resolves this member to a directory that exists, so it \
         must not be refused: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
