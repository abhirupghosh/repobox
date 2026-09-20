#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_modal::{
    HostedCheckoutLock, HostedCheckoutLockRelease, HostedCheckoutLockState, HostedRecord,
    ModalRuntime, record_path, write_hosted_record,
};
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
    let record = HostedRecord::reservation_for(
        repobox_runtime_modal::PROVIDER,
        "rbx-test",
        workspace_id,
        "feature/modal",
    );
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
    let held = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("first lock");
    let error = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").unwrap_err();
    assert_eq!(error.code, StackErrorCode::HostedCheckoutLockHeld.code());
    assert!(
        error.message.contains(
            &HostedCheckoutLock::path_for(&paths, &checkout)
                .display()
                .to_string()
        ),
        "the refusal must name the lock path so a human has a manual escape"
    );
    assert!(
        error.message.contains("environment `feature/modal`")
            && error
                .message
                .contains("repobox stack down --environment feature/modal --force"),
        "the refusal must name the owning environment and its exact recovery: {}",
        error.message
    );
    held.release().expect("release");
    assert!(!HostedCheckoutLock::is_held(&paths, &checkout));
    HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("lock after release");
}

/// The RAII half of ADR 0001 §8: an unhandled early return releases the lock.
#[test]
fn checkout_lock_releases_on_drop() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    {
        let _guard = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("lock");
        assert!(HostedCheckoutLock::is_held(&paths, &checkout));
    }
    assert!(
        !HostedCheckoutLock::is_held(&paths, &checkout),
        "dropping the guard must release the checkout lock"
    );
    HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("lock after drop");
}

/// A launched sandbox keeps its lock past the guard's scope; `down` clears it.
#[test]
fn retained_checkout_lock_outlives_the_guard() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal")
        .expect("lock")
        .retain();
    assert!(HostedCheckoutLock::is_held(&paths, &checkout));
    assert_eq!(
        HostedCheckoutLock::release_checkout_owned_by(&paths, &checkout, "feature/modal", false)
            .expect("release checkout"),
        HostedCheckoutLockRelease::Released
    );
    assert!(!HostedCheckoutLock::is_held(&paths, &checkout));
}

/// A released guard must not clobber the lock a later acquire took out.
#[test]
fn released_guard_does_not_clobber_a_later_lock() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal")
        .expect("first lock")
        .release()
        .expect("release");
    let second =
        HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("second lock");
    assert!(HostedCheckoutLock::is_held(&paths, &checkout));
    second.retain();
    assert!(HostedCheckoutLock::is_held(&paths, &checkout));
}

/// The lock is checkout-scoped, records are environment-scoped: a teardown of a
/// different environment must not release a live launch's checkout, or a second
/// `stack up` from the same checkout starts a second billed sandbox
/// (ADR 0001:413 "Two launches from one checkout remain forbidden").
#[test]
fn another_environment_cannot_release_this_environments_lock() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal")
        .expect("lock")
        .retain();

    assert!(!HostedCheckoutLock::is_held_by(&paths, &checkout, "main"));
    assert_eq!(
        HostedCheckoutLock::release_checkout_owned_by(&paths, &checkout, "main", false)
            .expect("foreign release"),
        HostedCheckoutLockRelease::ForeignOwner,
        "a foreign environment must not remove the lock"
    );
    assert!(HostedCheckoutLock::is_held(&paths, &checkout));
    assert_eq!(
        HostedCheckoutLock::owner(&paths, &checkout).map(|owner| owner.environment),
        Some("feature/modal".to_owned())
    );

    assert!(HostedCheckoutLock::is_held_by(
        &paths,
        &checkout,
        "feature/modal"
    ));
    assert_eq!(
        HostedCheckoutLock::release_checkout_owned_by(&paths, &checkout, "feature/modal", false)
            .expect("owner release"),
        HostedCheckoutLockRelease::Released
    );
    assert!(!HostedCheckoutLock::is_held(&paths, &checkout));
}

/// A lock whose body cannot be read is **held by someone unknown**, not
/// ownerless. Reading it as ownerless is the TOCTOU half of the race: a
/// concurrent `stack down` for a foreign environment that caught the lock
/// mid-publication used to delete it, leaving the launch that owned it
/// unprotected and letting the next `stack up` bill a second sandbox.
///
/// Every shape an interrupted or corrupt publication can leave behind is
/// covered: empty (the old create-then-write window), partial JSON, valid JSON
/// of the wrong shape, and valid JSON with an empty environment.
#[test]
fn an_unreadable_lock_is_held_by_unknown_and_only_force_clears_it() {
    for body in [
        b"".as_slice(),
        br#"{"environment":"feature/mo"#.as_slice(),
        br#"{"unrelated":true}"#.as_slice(),
        br#"{"environment":"","acquired_at":""}"#.as_slice(),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let checkout: PathBuf = directory.path().join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        let paths = paths(directory.path());
        let path = HostedCheckoutLock::path_for(&paths, &checkout);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();

        assert!(HostedCheckoutLock::owner(&paths, &checkout).is_none());
        assert!(HostedCheckoutLock::owner_unknown(&paths, &checkout));
        assert_eq!(
            HostedCheckoutLock::state(&paths, &checkout),
            HostedCheckoutLockState::HeldByUnknown
        );
        // No environment owns it, so no environment-scoped teardown clears it.
        for environment in ["main", "feature/modal", ""] {
            assert!(
                !HostedCheckoutLock::is_held_by(&paths, &checkout, environment),
                "{body:?} must not read as owned by `{environment}`"
            );
            assert_eq!(
                HostedCheckoutLock::release_checkout_owned_by(
                    &paths,
                    &checkout,
                    environment,
                    false
                )
                .expect("unforced release"),
                HostedCheckoutLockRelease::OwnerUnknown,
                "{body:?} must survive an unforced `down --environment {environment}`"
            );
            assert!(HostedCheckoutLock::is_held(&paths, &checkout));
        }
        // `--force` is the one escape, so the state stays recoverable.
        assert_eq!(
            HostedCheckoutLock::release_checkout_owned_by(&paths, &checkout, "main", true)
                .expect("forced release"),
            HostedCheckoutLockRelease::Released
        );
        assert!(!HostedCheckoutLock::is_held(&paths, &checkout));
    }
}

/// The other half: the lock must never *be* in that unreadable state as a
/// result of a normal acquire. Publication is staged and linked into place, so
/// the first observable content at the lock path is already a complete owner
/// record — there is no window for the reader above to catch.
#[test]
fn acquire_publishes_the_owner_atomically_with_the_lock_file() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    let path = HostedCheckoutLock::path_for(&paths, &checkout);

    // A watcher polling as tightly as it can never observes the path existing
    // without a parseable owner. With create-then-write this loop catches the
    // zero-length window; with staged publication there is nothing to catch.
    let watcher = {
        let path = path.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut sightings = 0_u32;
            let mut ownerless = 0_u32;
            while std::time::Instant::now() < deadline {
                if let Ok(body) = fs::read(&path) {
                    sightings += 1;
                    if serde_json::from_slice::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("environment")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .is_none_or(|environment| environment.is_empty())
                    {
                        ownerless += 1;
                    }
                    if sightings > 200 {
                        break;
                    }
                }
            }
            (sightings, ownerless)
        })
    };
    // Give the watcher a moment to start polling an absent path first.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let guard = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("lock");
    guard.retain();
    let (sightings, ownerless) = watcher.join().expect("watcher");

    assert!(sightings > 0, "the watcher never observed the lock file");
    assert_eq!(
        ownerless, 0,
        "the lock path was observable without its owner {ownerless} times"
    );
    assert_eq!(
        HostedCheckoutLock::owner(&paths, &checkout).map(|owner| owner.environment),
        Some("feature/modal".to_owned())
    );
    // Staging files are private to the acquire that wrote them.
    let leftovers = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".staging-"))
        .count();
    assert_eq!(leftovers, 0, "acquire left a staging file behind");
}

/// Exclusivity survives the staged publication: `link` fails `EEXIST` where the
/// old `create_new` did, so a second acquire is still refused. A `rename`-based
/// publication would have silently replaced the first lock.
#[test]
fn staged_publication_still_refuses_a_second_acquire() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal")
        .expect("first lock")
        .retain();

    let error = HostedCheckoutLock::acquire(&paths, &checkout, "other/env")
        .expect_err("a second acquire must be refused");
    assert_eq!(error.code, "hosted_checkout_lock_held");
    assert!(
        error.message.contains("feature/modal"),
        "the refusal must name the holder: {}",
        error.message
    );
    assert_eq!(
        HostedCheckoutLock::owner(&paths, &checkout).map(|owner| owner.environment),
        Some("feature/modal".to_owned()),
        "the second acquire must not have replaced the first lock's owner"
    );
}

/// An unknown-owner lock still names `--force` in the refusal, so the one
/// recovery that works is discoverable from the error alone.
#[test]
fn an_unknown_owner_lock_directs_recovery_to_force() {
    let directory = tempfile::tempdir().unwrap();
    let checkout: PathBuf = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    let path = HostedCheckoutLock::path_for(&paths, &checkout);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"").unwrap();

    let error = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect_err("held");
    assert_eq!(error.code, "hosted_checkout_lock_held");
    assert!(
        error.message.contains("could not be read"),
        "the refusal must say the owner is unknown: {}",
        error.message
    );
    assert!(
        error.message.contains("repobox stack down --force"),
        "the refusal must name the only recovery: {}",
        error.message
    );
}

/// `expires_at` and `ttl_seconds` describe one TTL, not two hand-kept copies.
#[test]
fn record_expiry_is_derived_from_the_ttl_constant() {
    let record = HostedRecord::reservation_for(
        repobox_runtime_modal::PROVIDER,
        "rbx-test",
        Uuid::nil(),
        "feature/modal",
    );
    assert_eq!(
        record.ttl_seconds,
        repobox_runtime_modal::HOSTED_TTL_SECONDS
    );
    assert_eq!(
        (record.expires_at - record.launched_at).num_seconds(),
        i64::try_from(record.ttl_seconds).unwrap()
    );
}

/// A runtime pointed at `checkout`/`environment` inside `root`'s state tree.
fn runtime(root: &std::path::Path, checkout: &std::path::Path, environment: &str) -> ModalRuntime {
    ModalRuntime::for_workspace(
        checkout.to_path_buf(),
        Uuid::parse_str(WORKSPACE_UUID).unwrap(),
        environment,
        paths(root),
        checkout.join("../neura-frontend"),
    )
}

const WORKSPACE_UUID: &str = "0a6d2cb9-23ea-4b7f-a74f-70855a32e680";

/// The ordinary case: a launch that still owns its lock releases it.
#[test]
fn a_failed_launch_releases_the_lock_it_actually_published() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    let lock = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("lock");
    let mut record = HostedRecord::reservation_for(
        repobox_runtime_modal::PROVIDER,
        "rbx-exited",
        Uuid::parse_str(WORKSPACE_UUID).unwrap(),
        "feature/modal",
    );
    record.checkout_lock = Some(lock.identity());
    lock.retain();

    let release = runtime(directory.path(), &checkout, "feature/modal")
        .release_checkout_lock_for_exited_sandbox(&record);

    assert_eq!(release, "released");
    assert!(!HostedCheckoutLock::is_held(&paths, &checkout));
}

/// The release must be an *identity* operation, not an environment match.
///
/// This call can arrive arbitrarily late: a `stack down` or `stack prune` may
/// already have cleared the dying launch's lock, and a replacement `stack up`
/// on the same checkout and environment may already hold a new one. Releasing
/// by environment would unlink the replacement's lock and let a third launch
/// bill a second concurrent sandbox — the failure the lock exists to prevent.
#[test]
fn a_failed_launch_never_releases_a_replacement_launchs_lock() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());

    // The dying launch takes a lock and records its identity.
    let first = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("lock");
    let mut record = HostedRecord::reservation_for(
        repobox_runtime_modal::PROVIDER,
        "rbx-exited",
        Uuid::parse_str(WORKSPACE_UUID).unwrap(),
        "feature/modal",
    );
    record.checkout_lock = Some(first.identity());
    // Something else clears it — a teardown, or the machine-wide reap.
    first.release().expect("release the first lock");
    // …and a replacement launch takes the checkout, same environment.
    let replacement = HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal")
        .expect("the replacement acquires freely");
    let replacement_identity = replacement.identity();
    replacement.retain();

    // Only now does the dying launch's gate observe the exit.
    let release = runtime(directory.path(), &checkout, "feature/modal")
        .release_checkout_lock_for_exited_sandbox(&record);

    assert_eq!(
        release, "superseded",
        "the lock present belongs to a newer launch, so it is not this one's to remove"
    );
    assert!(
        HostedCheckoutLock::is_held(&paths, &checkout),
        "the replacement launch must still hold its checkout"
    );
    assert_eq!(
        HostedCheckoutLock::owner(&paths, &checkout).map(|owner| owner.nonce),
        Some(replacement_identity.nonce),
        "and it must be the very lock the replacement published"
    );
}

/// A record written before `checkout_lock` shipped names no lock. Guessing one
/// by environment is the same bug as above, so it releases nothing and says so.
#[test]
fn a_launch_that_cannot_name_its_lock_releases_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = directory.path().join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let paths = paths(directory.path());
    HostedCheckoutLock::acquire(&paths, &checkout, "feature/modal")
        .expect("lock")
        .retain();
    let record = HostedRecord::reservation_for(
        repobox_runtime_modal::PROVIDER,
        "rbx-legacy",
        Uuid::parse_str(WORKSPACE_UUID).unwrap(),
        "feature/modal",
    );
    assert!(record.checkout_lock.is_none());

    let release = runtime(directory.path(), &checkout, "feature/modal")
        .release_checkout_lock_for_exited_sandbox(&record);

    assert_eq!(release, "unrecorded");
    assert!(
        HostedCheckoutLock::is_held(&paths, &checkout),
        "a lock this launch cannot prove is its own stays where it is"
    );
}
