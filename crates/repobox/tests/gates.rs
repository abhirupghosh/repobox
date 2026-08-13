#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Returns the body of the `quality:` job from `.github/workflows/ci.yml`,
/// bounded to that job so a gate that survives elsewhere in the file (for
/// example the `cargo test` command the macOS job also runs) cannot make the
/// drift check pass falsely.
fn quality_job_block(workflow: &str) -> String {
    let mut lines = workflow.lines();
    let mut block = String::new();
    for line in lines.by_ref() {
        if line == "  quality:" {
            block.push_str(line);
            block.push('\n');
            break;
        }
    }
    assert!(
        !block.is_empty(),
        "could not find the `quality:` job in .github/workflows/ci.yml"
    );
    for line in lines {
        // A sibling top-level job starts at exactly two spaces of indent.
        if line.starts_with("  ") && !line[2..].starts_with(' ') && !line[2..].is_empty() {
            break;
        }
        block.push_str(line);
        block.push('\n');
    }
    block
}

/// Keeps `scripts/verify-package.sh --list` honest against the `quality`
/// job's eight steps in `.github/workflows/ci.yml`: if either drifts from
/// the other, this test fails the build.
#[test]
fn verify_package_gates_match_ci() {
    let repository_root = repository_root();
    let output = Command::new(repository_root.join("scripts/verify-package.sh"))
        .arg("--list")
        .current_dir(&repository_root)
        .output()
        .unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8(output.stdout).unwrap();
    let gates: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        gates.len(),
        8,
        "expected exactly eight gates, got {gates:?}"
    );

    let workflow = fs::read_to_string(repository_root.join(".github/workflows/ci.yml")).unwrap();
    let quality = quality_job_block(&workflow);
    for gate in gates {
        assert!(
            quality.contains(gate),
            "gate not found verbatim in the `quality` job of .github/workflows/ci.yml: {gate}"
        );
    }
}

/// Regression guard for "failed gate status is discarded": a gate that exits
/// nonzero must abort `scripts/verify-package.sh` with that exact status and
/// name the offender, never swallow the failure into a success.
#[test]
fn a_failing_gate_aborts_with_its_exit_status() {
    let repository_root = repository_root();
    let script = fs::read_to_string(repository_root.join("scripts/verify-package.sh")).unwrap();

    // Swap the real gate list for a single gate that fails with a distinctive,
    // non-swallowable exit code, exercising the runner's failure path only.
    let start = script
        .find("gates=(")
        .expect("gates=( array in verify-package.sh");
    let end = start
        + script[start..]
            .find("\n)")
            .expect("closing ) of the gates array");
    let patched = format!(
        "{}gates=(\n  \"bash -c 'exit 7'\"{}",
        &script[..start],
        &script[end..]
    );

    // Cargo can run this integration test concurrently from several stacked
    // worktrees that share one target directory. A fixed executable path lets
    // one process truncate the script while another is executing it, which
    // fails on Linux with ETXTBSY. Isolate each process's executable instead.
    let temp_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let script_path = temp_dir.path().join("verify-package-failing-gate.sh");
    fs::write(&script_path, patched).unwrap();
    // Interpret the freshly written fixture instead of executing it directly.
    // Linux can reject a direct exec with ETXTBSY while the filesystem still
    // considers the new file writable; Bash reading it has no such race.
    let output = Command::new("bash")
        .arg(&script_path)
        .current_dir(&repository_root)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "verify-package.sh must exit nonzero when a gate fails"
    );
    assert_eq!(
        output.status.code(),
        Some(7),
        "verify-package.sh must propagate the failing gate's exit status"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("FAILED:"),
        "verify-package.sh must report the failing gate on stderr; got: {stderr}"
    );
}
