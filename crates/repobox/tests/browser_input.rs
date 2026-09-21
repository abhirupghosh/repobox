#![cfg(unix)]

use assert_cmd::Command;

#[test]
fn credential_bearing_pr_url_is_rejected_without_progress_or_secret_output() {
    let directory = tempfile::tempdir().unwrap();
    let secret = "publisher-credential-regression-sentinel";
    let url = format!("https://user:{secret}@github.com/example/project/pull/42");
    // No workspace or provider is configured: URL validation must precede both.
    let result = Command::cargo_bin("repobox")
        .unwrap()
        .current_dir(directory.path())
        .args([
            "--json",
            "evidence",
            "publish",
            "ev_018f6f4e-7040-7000-8000-000000000001",
            "--pr",
            &url,
        ])
        .assert()
        .failure();
    let output = result.get_output();
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_pr_url");
    assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&url));
}
