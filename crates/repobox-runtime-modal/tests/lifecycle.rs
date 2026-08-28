#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_modal::{HostedCheckoutLock, HostedRecord, record_path, write_hosted_record};
use uuid::Uuid;

fn paths(root: &std::path::Path) -> RepoboxPaths {
    RepoboxPaths {
        config_dir: root.join("config"),
        state_dir: root.join("state"),
        cache_dir: root.join("cache"),
    }
}

#[test]
fn hosted_record_is_written_mode_0600() {
    let directory = tempfile::tempdir().unwrap();
    let paths = paths(directory.path());
    let workspace_id = Uuid::new_v4();
    let record = HostedRecord::reservation("rbx-test", workspace_id, "feature/modal");
    let path = record_path(&paths, workspace_id, "feature/modal", "launch-1");
    write_hosted_record(&path, &record).expect("write record");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let contents = fs::read_to_string(&path).unwrap();
    assert!(contents.contains("\"provider\": \"modal\""));
    assert!(contents.contains("\"sandbox_id\": null"));
    assert!(contents.contains("\"tunnels\": {}"));
    assert!(!contents.contains("xata"));
}

#[test]
fn checkout_lock_fails_when_held() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    let held = HostedCheckoutLock::acquire(&paths, &checkout).expect("first lock");
    let error = HostedCheckoutLock::acquire(&paths, &checkout).unwrap_err();
    assert_eq!(error.code, StackErrorCode::HostedCheckoutLockHeld.code());
    held.release().expect("release");
    HostedCheckoutLock::acquire(&paths, &checkout).expect("lock after release");
}
