#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

/// Keeps `scripts/verify-package.sh --list` honest against the `quality`
/// job's eight steps in `.github/workflows/ci.yml`: if either drifts from
/// the other, this test fails the build.
#[test]
fn verify_package_gates_match_ci() {
    let repository_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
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
    for gate in gates {
        assert!(
            workflow.contains(gate),
            "gate not found verbatim in .github/workflows/ci.yml: {gate}"
        );
    }
}
