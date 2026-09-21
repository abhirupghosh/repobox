#![cfg(unix)]

use std::path::Path;
use std::process::Command;

#[test]
fn browser_transport_owns_sessions_and_private_artifacts() {
    let test = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser_transport.py");
    let output = Command::new("python3")
        .arg(test)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("Python 3 is required for the Daytona browser transport tests");
    assert!(
        output.status.success(),
        "browser transport tests failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
