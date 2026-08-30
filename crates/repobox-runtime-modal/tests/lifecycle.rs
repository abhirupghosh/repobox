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
    assert!(
        error.message.contains(
            &HostedCheckoutLock::path_for(&paths, &checkout)
                .display()
                .to_string()
        ),
        "the refusal must name the lock path so a human has a manual escape"
    );
    held.release().expect("release");
    assert!(!HostedCheckoutLock::is_held(&paths, &checkout));
    HostedCheckoutLock::acquire(&paths, &checkout).expect("lock after release");
}

/// The RAII half of ADR 0001 §8: an unhandled early return releases the lock.
#[test]
fn checkout_lock_releases_on_drop() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    {
        let _guard = HostedCheckoutLock::acquire(&paths, &checkout).expect("lock");
        assert!(HostedCheckoutLock::is_held(&paths, &checkout));
    }
    assert!(
        !HostedCheckoutLock::is_held(&paths, &checkout),
        "dropping the guard must release the checkout lock"
    );
    HostedCheckoutLock::acquire(&paths, &checkout).expect("lock after drop");
}

/// A launched sandbox keeps its lock past the guard's scope; `down` clears it.
#[test]
fn retained_checkout_lock_outlives_the_guard() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    HostedCheckoutLock::acquire(&paths, &checkout)
        .expect("lock")
        .retain();
    assert!(HostedCheckoutLock::is_held(&paths, &checkout));
    HostedCheckoutLock::release_checkout(&paths, &checkout).expect("release checkout");
    assert!(!HostedCheckoutLock::is_held(&paths, &checkout));
}

/// A released guard must not clobber the lock a later acquire took out.
#[test]
fn released_guard_does_not_clobber_a_later_lock() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    HostedCheckoutLock::acquire(&paths, &checkout)
        .expect("first lock")
        .release()
        .expect("release");
    let second = HostedCheckoutLock::acquire(&paths, &checkout).expect("second lock");
    assert!(HostedCheckoutLock::is_held(&paths, &checkout));
    second.retain();
    assert!(HostedCheckoutLock::is_held(&paths, &checkout));
}

/// `expires_at` and `ttl_seconds` describe one TTL, not two hand-kept copies.
#[test]
fn record_expiry_is_derived_from_the_ttl_constant() {
    let record = HostedRecord::reservation("rbx-test", Uuid::nil(), "feature/modal");
    assert_eq!(
        record.ttl_seconds,
        repobox_runtime_modal::HOSTED_TTL_SECONDS
    );
    assert_eq!(
        (record.expires_at - record.launched_at).num_seconds(),
        i64::try_from(record.ttl_seconds).unwrap()
    );
}
