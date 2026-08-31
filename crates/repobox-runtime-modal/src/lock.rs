use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};
use sha2::{Digest, Sha256};

/// The environment whose launch owns a checkout lock.
///
/// The lock file used to be zero bytes, which made it impossible to tell whose
/// launch it belonged to; every reader could only see "a lock exists". Recording
/// the owner is what lets `stack down` refuse to release a *different*
/// environment's live launch (see [`CheckoutLock::is_held_by`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckoutLockOwner {
    pub environment: String,
    #[serde(default)]
    pub acquired_at: String,
}

/// What a checkout's lock file says about who holds it.
///
/// The middle state is the one that matters: a lock whose body cannot be read
/// or parsed is **held by someone unknown**, never ownerless. Reading an
/// unreadable lock as "no owner, so anyone may clear it" is what let an
/// overlapping foreign-environment `stack down` delete a live launch's lock —
/// the same principle the hosted record sweep already encodes, where an
/// unreadable record tree reaps nothing rather than guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutLockState {
    /// No lock file for this checkout.
    Absent,
    /// A lock whose owning environment is recorded and readable.
    HeldBy(CheckoutLockOwner),
    /// A lock that exists but whose owner cannot be established: a truncated or
    /// corrupt body, a body this build cannot parse, or an unreadable file.
    /// Only `stack down --force` clears it.
    HeldByUnknown,
}

/// RAII guard over the per-checkout hosted launch lock.
///
/// ADR 0001 §8: "Release the checkout lock on down or failed create." The guard
/// releases on drop so that *every* early return between `acquire` and a proven
/// launch — including `?` on an error nobody anticipated — frees the checkout.
/// A launch that actually produced a sandbox calls [`CheckoutLock::retain`] to
/// hand the lock over to the sandbox's lifetime; `stack down` then clears it
/// through [`CheckoutLock::release_checkout_owned_by`].
///
/// The lock is *checkout*-scoped — ADR 0001:413 "Two launches from one checkout
/// remain forbidden" — while hosted records are workspace+environment-scoped.
/// The lock therefore records its owning environment so a teardown scoped to
/// another environment cannot release it.
#[derive(Debug)]
pub struct CheckoutLock {
    path: PathBuf,
    armed: bool,
}

impl CheckoutLock {
    pub fn acquire(paths: &RepoboxPaths, checkout: &Path, environment: &str) -> Result<Self> {
        let path = lock_path(paths, checkout);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(lock_io)?;
        }
        let owner = CheckoutLockOwner {
            environment: environment.to_owned(),
            acquired_at: chrono::Utc::now().to_rfc3339(),
        };
        let body = serde_json::to_vec(&owner).map_err(|error| {
            StackErrorCode::HostedRecordPermission.error(format!(
                "could not encode the hosted checkout lock: {error}"
            ))
        })?;

        // Publish the lock atomically: the lock path must never be observable
        // without its owner. Creating the file first and writing the owner
        // second leaves a window where the path exists with a zero-length body,
        // and a concurrent reader in that window sees "a lock with no owner" —
        // which an overlapping `stack down` for another environment used to
        // treat as clearable, deleting the lock out from under a launch that
        // was still running and letting the next `stack up` bill a second
        // sandbox.
        //
        // Staged write plus `hard_link`, not plus `rename`: a rename would
        // publish the body atomically but *replace* an existing lock, so two
        // launches could both believe they hold it. `link` is equally atomic
        // and additionally fails `EEXIST`, which is the exclusivity this lock
        // exists for. Same directory, so same filesystem.
        let staging = staging_path(&path);
        write_staged_lock(&staging, &body)?;
        let linked = fs::hard_link(&staging, &path);
        // The staging name is never read by anyone; drop it either way. Only a
        // `SIGKILL` between the two calls can strand one, and a stranded
        // staging file is inert: every reader resolves the canonical path.
        let _ = fs::remove_file(&staging);

        match linked {
            Ok(()) => Ok(Self { path, armed: true }),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(Self::held_error(&path))
            }
            Err(error) => Err(lock_io(error)),
        }
    }

    /// The `hosted_checkout_lock_held` refusal, naming whoever holds it.
    fn held_error(path: &Path) -> RepoboxError {
        let (held_by, recovery) = match read_owner(path) {
            Some(owner) => (
                format!(" for environment `{}` ", owner.environment),
                format!(
                    " Run `repobox stack down --environment {} --force` to release it.",
                    owner.environment
                ),
            ),
            // Fail closed and say why: an unreadable lock is not an unowned
            // one, so the recovery is the explicit `--force` rather than a
            // teardown of some environment we would be guessing at.
            None => (
                " whose owning environment could not be read ".to_owned(),
                " The lock body is missing or unreadable, so no teardown scoped to an environment will clear it; run `repobox stack down --force`."
                    .to_owned(),
            ),
        };
        StackErrorCode::HostedCheckoutLockHeld.error(format!(
            "another hosted Modal launch{held_by}already holds the checkout lock for this worktree ({}).{recovery}",
            path.display()
        ))
    }

    /// Release now. Consuming the guard also disarms the drop-time release, so a
    /// later `acquire` for the same checkout cannot be clobbered by this guard.
    pub fn release(mut self) -> Result<()> {
        self.armed = false;
        remove_lock_file(&self.path)
    }

    /// Hand the lock to a launched sandbox: the file outlives this guard and is
    /// cleared by `stack down`.
    pub fn retain(mut self) {
        self.armed = false;
    }

    /// Release the checkout lock only when this environment owns it.
    ///
    /// Returns whether a lock file was removed. A teardown scoped to another
    /// environment leaves a live launch's lock alone: releasing it would let a
    /// second `stack up` from the same checkout take out a second billed
    /// sandbox, which ADR 0001:413 forbids.
    ///
    /// A lock whose owner cannot be read is cleared only under `force`. It is
    /// the state an interrupted acquire or a corrupt body leaves behind, and it
    /// is indistinguishable from a live launch's lock, so an unforced teardown
    /// must not guess.
    pub fn release_checkout_owned_by(
        paths: &RepoboxPaths,
        checkout: &Path,
        environment: &str,
        force: bool,
    ) -> Result<bool> {
        let clearable = match Self::state(paths, checkout) {
            CheckoutLockState::Absent => false,
            CheckoutLockState::HeldBy(owner) => owner.environment == environment,
            CheckoutLockState::HeldByUnknown => force,
        };
        if !clearable {
            return Ok(false);
        }
        remove_lock_file(&lock_path(paths, checkout))?;
        Ok(true)
    }

    /// Whether a lock file exists for this checkout, launch record or not.
    pub fn is_held(paths: &RepoboxPaths, checkout: &Path) -> bool {
        lock_path(paths, checkout).exists()
    }

    /// Who holds this checkout's lock, if anyone.
    pub fn state(paths: &RepoboxPaths, checkout: &Path) -> CheckoutLockState {
        let path = lock_path(paths, checkout);
        if !path.exists() {
            return CheckoutLockState::Absent;
        }
        read_owner(&path).map_or(CheckoutLockState::HeldByUnknown, CheckoutLockState::HeldBy)
    }

    /// Whether a lock exists for this checkout *and* this environment owns it.
    ///
    /// Fail-closed: a lock whose owner cannot be read answers `false` for every
    /// environment, so no environment-scoped teardown clears it. `--force` is
    /// the only escape, via [`Self::release_checkout_owned_by`].
    pub fn is_held_by(paths: &RepoboxPaths, checkout: &Path, environment: &str) -> bool {
        matches!(
            Self::state(paths, checkout),
            CheckoutLockState::HeldBy(owner) if owner.environment == environment
        )
    }

    /// Whether a lock exists whose owning environment cannot be established.
    pub fn owner_unknown(paths: &RepoboxPaths, checkout: &Path) -> bool {
        Self::state(paths, checkout) == CheckoutLockState::HeldByUnknown
    }

    /// The environment recorded in this checkout's lock, when there is one.
    pub fn owner(paths: &RepoboxPaths, checkout: &Path) -> Option<CheckoutLockOwner> {
        read_owner(&lock_path(paths, checkout))
    }

    /// The lock file this checkout would use; named in operator-facing errors.
    pub fn path_for(paths: &RepoboxPaths, checkout: &Path) -> PathBuf {
        lock_path(paths, checkout)
    }
}

impl Drop for CheckoutLock {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A private, per-acquire name beside the lock: same directory, so the
/// subsequent `hard_link` stays within one filesystem. Uniqueness is per
/// attempt rather than per process, because two threads in one test binary
/// acquire locks for different checkouts concurrently.
fn staging_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".staging-{}", uuid::Uuid::new_v4()));
    path.with_file_name(name)
}

/// Write the complete lock body to `staging`, 0600, before anything links it
/// into place. Nothing reads this path; it exists only so the canonical path
/// can appear already-populated.
fn write_staged_lock(staging: &Path, body: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(staging).map_err(lock_io)?;
    file.write_all(body).map_err(lock_io)?;
    // The link below publishes the body to every other process; flush this
    // handle's buffers before it does.
    file.flush().map_err(lock_io)
}

/// The owner recorded in a lock body, or `None` when it cannot be established.
///
/// `None` means "unknown", never "unowned" — see [`CheckoutLockState`]. An
/// empty environment counts as unknown too: it is what a partially written or
/// hand-truncated body decodes to, and treating it as a real owner would let
/// `--environment ''` clear somebody else's lock.
fn read_owner(path: &Path) -> Option<CheckoutLockOwner> {
    let body = fs::read(path).ok()?;
    let owner = serde_json::from_slice::<CheckoutLockOwner>(&body).ok()?;
    (!owner.environment.is_empty()).then_some(owner)
}

fn remove_lock_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(lock_io(error)),
    }
}

fn lock_path(paths: &RepoboxPaths, checkout: &Path) -> PathBuf {
    let canonical = fs::canonicalize(checkout).unwrap_or_else(|_| checkout.to_path_buf());
    paths
        .state_dir
        .join("hosted/modal/locks")
        .join(hex::encode(Sha256::digest(
            canonical.to_string_lossy().as_bytes(),
        )))
}

fn lock_io(error: io::Error) -> RepoboxError {
    if error.kind() == io::ErrorKind::PermissionDenied {
        StackErrorCode::HostedRecordPermission
            .error(format!("could not write the hosted checkout lock: {error}"))
    } else {
        error.into()
    }
}
