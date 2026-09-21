use std::path::Path;
use std::process::Command;

#[test]
fn browser_worker_protocol_and_action_guards() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("browser/tests/unit.test.cjs");
    let output = Command::new("node")
        .arg("--test")
        .arg(tests)
        .output()
        .expect("Node.js 22 or newer is required for browser worker contract tests");
    assert!(
        output.status.success(),
        "browser worker tests failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
