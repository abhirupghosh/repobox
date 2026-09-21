#![cfg(unix)]

use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

#[test]
fn browser_transport_owns_sessions_and_private_artifacts() {
    let temporary = tempfile::tempdir().unwrap();
    let target = temporary.path().join("target");
    std::fs::create_dir(&target).unwrap();
    // macOS uses long temporary paths through /var -> /private/var. Exercise
    // both properties on every platform without weakening remote path checks.
    let alias = temporary
        .path()
        .join("redirected-macos-style-temporary-directory-".repeat(3));
    symlink(&target, &alias).unwrap();
    let test = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser_transport.py");
    let output = Command::new("python3")
        .arg(test)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("TMPDIR", &alias)
        .output()
        .expect("Python 3 is required for the Daytona browser transport tests");
    assert!(
        output.status.success(),
        "browser transport tests failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
