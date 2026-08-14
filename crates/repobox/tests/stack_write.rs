#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use std::io::Write as _;
#[cfg(target_os = "linux")]
use std::process::Stdio;

use assert_cmd::Command;

const APP_SOURCE: &str = "preprod:/repobox:XATA_PREPROD_APP_URL";
const SECRET_SENTINEL: &str = "p1b10-secret-sentinel-must-not-leak";

fn workspace() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("create workspace");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/neura-workspace/repobox.workspace.yml"),
        directory.path().join("repobox.workspace.yml"),
    )
    .expect("copy workspace manifest");
    directory
}

fn command(repository: &Path) -> Command {
    let mut command = Command::cargo_bin("repobox").expect("repobox binary");
    let home = repository.join("home");
    command
        .current_dir(repository)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", repository.join("xdg/config"))
        .env("XDG_STATE_HOME", repository.join("xdg/state"))
        .env("XDG_CACHE_HOME", repository.join("xdg/cache"))
        .env("REPOBOX_NO_UPDATE_CHECK", "1")
        .env("P1B10_SENTINEL", SECRET_SENTINEL)
        .env_remove("REPOBOX_LOCAL")
        .env_remove("REPOBOX_BRANCH");
    command
}

fn output_text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn manifest(repository: &Path) -> PathBuf {
    repository.join("repobox.workspace.yml")
}

#[test]
fn stack_write_refuses_invalid_mode_and_unapproved_noninteractive_use() {
    let workspace = workspace();
    let manifest_path = manifest(workspace.path());
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents.replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    consumes: [postgres]\n    publishes:\n",
        1,
    );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
    let invalid = command(workspace.path())
        .args([
            "stack",
            "up",
            "--environment",
            "feature/p1b10",
            "--local",
            "api",
            "--branch",
            "postgres",
            "--write",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run invalid-mode command");
    assert_eq!(invalid.status.code(), Some(2));
    let invalid_text = output_text(&invalid);
    assert!(invalid_text.contains("write_escalation_invalid_mode"));
    assert!(!invalid_text.contains(SECRET_SENTINEL));

    let unapproved = command(workspace.path())
        .args([
            "stack",
            "up",
            "--environment",
            "feature/p1b10",
            "--local",
            "api",
            "--write",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run unapproved command");
    assert_eq!(unapproved.status.code(), Some(2));
    let unapproved_text = output_text(&unapproved);
    assert!(unapproved_text.contains("write_escalation_requires_approval"));
    assert!(!unapproved_text.contains("secret_source_"));
    assert!(!unapproved_text.contains(SECRET_SENTINEL));
}

#[test]
fn stack_write_dry_run_is_secret_free_and_offline() {
    let workspace = workspace();
    let manifest_path = manifest(workspace.path());
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents.replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    consumes: [postgres]\n    publishes:\n",
        1,
    );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
    let original = fs::read(manifest(workspace.path())).expect("read manifest");
    let output = command(workspace.path())
        .env("PATH", "/path-with-no-infisical")
        .args([
            "stack",
            "up",
            "--environment",
            "feature/p1b10",
            "--local",
            "api",
            "--write",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run dry-run command");
    assert!(output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(text.contains(APP_SOURCE));
    assert!(!text.contains(SECRET_SENTINEL));
    assert!(!text.contains("postgres://"));
    assert_eq!(fs::read(manifest(workspace.path())).unwrap(), original);
    assert!(!workspace.path().join("xdg/state").exists());
}

#[test]
fn stack_write_confirmation_is_one_invocation_only() {
    let workspace = workspace();
    let manifest_path = manifest(workspace.path());
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents.replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    consumes: [postgres]\n    publishes:\n",
        1,
    );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
    let original = fs::read(manifest(workspace.path())).expect("read manifest");
    for _ in 0..2 {
        let output = command(workspace.path())
            .env("PATH", "/path-with-no-infisical")
            .args([
                "stack",
                "up",
                "--environment",
                "feature/p1b10",
                "--local",
                "api",
                "--write",
                "--yes",
                "--dry-run",
                "--json",
                "--no-input",
            ])
            .output()
            .expect("run approved dry-run command");
        assert!(output.status.success(), "{}", output_text(&output));
        assert!(output_text(&output).contains(APP_SOURCE));
    }
    assert_eq!(fs::read(manifest(workspace.path())).unwrap(), original);
    assert!(!String::from_utf8_lossy(&original).contains("write:"));

    #[cfg(target_os = "linux")]
    {
        // `script` gives both stdin and stderr a real PTY. A negative response
        // must use the same stable refusal and stop before the deliberately absent
        // credential-source binary could be reached.
        let binary = assert_cmd::cargo::cargo_bin!("repobox");
        let command_line = format!(
            "{} stack up --environment feature/p1b10 --local api --write --json",
            binary.display()
        );
        let mut declined = std::process::Command::new("/usr/bin/script")
            .args(["-qefc", &command_line, "/dev/null"])
            .current_dir(workspace.path())
            .env("HOME", workspace.path().join("home"))
            .env("XDG_CONFIG_HOME", workspace.path().join("xdg/config"))
            .env("XDG_STATE_HOME", workspace.path().join("xdg/state"))
            .env("XDG_CACHE_HOME", workspace.path().join("xdg/cache"))
            .env("REPOBOX_NO_UPDATE_CHECK", "1")
            .env("PATH", "/path-with-no-infisical")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn PTY-backed command");
        declined
            .stdin
            .as_mut()
            .expect("PTY stdin")
            .write_all(b"no\n")
            .expect("decline prompt");
        let declined = declined.wait_with_output().expect("wait for decline");
        assert_eq!(declined.status.code(), Some(2));
        let declined_text = output_text(&declined);
        assert!(declined_text.contains("write_escalation_requires_approval"));
        assert!(!declined_text.contains("secret_source_"));
    }
}

#[test]
fn stack_write_never_injects_alembic_or_leaks_credentials() {
    let workspace = workspace();
    let manifest_path = manifest(workspace.path());
    let manifest_contents = fs::read_to_string(&manifest_path).expect("read workspace manifest");
    let manifest_contents = manifest_contents.replacen(
        "      health: /health\n    publishes:\n",
        "      health: /health\n    consumes: [postgres]\n    publishes:\n",
        1,
    );
    fs::write(&manifest_path, manifest_contents).expect("write workspace manifest");
    let output = command(workspace.path())
        .env("ALEMBIC_DATABASE_URL", SECRET_SENTINEL)
        .env("XATA_PREPROD_APP_URL", SECRET_SENTINEL)
        .env("PATH", "/path-with-no-infisical")
        .args([
            "stack",
            "up",
            "--environment",
            "feature/p1b10",
            "--local",
            "api",
            "--write",
            "--dry-run",
            "--json",
            "--no-input",
        ])
        .output()
        .expect("run secret-free plan");
    assert!(output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(text.contains(APP_SOURCE));
    assert!(!text.contains("ALEMBIC_DATABASE_URL"));
    assert!(!text.contains(SECRET_SENTINEL));
    assert!(!workspace.path().join("neura.config.yaml").exists());
}
