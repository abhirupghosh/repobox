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
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                // Armed before the write: a failed write releases the file it
                // just created instead of stranding an ownerless lock.
                let guard = Self {
                    path: path.clone(),
                    armed: true,
                };
                let owner = CheckoutLockOwner {
                    environment: environment.to_owned(),
                    acquired_at: chrono::Utc::now().to_rfc3339(),
                };
                let body = serde_json::to_vec(&owner).map_err(|error| {
                    StackErrorCode::HostedRecordPermission.error(format!(
                        "could not encode the hosted checkout lock: {error}"
                    ))
                })?;
                file.write_all(&body).map_err(lock_io)?;
                Ok(guard)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let held_by = read_owner(&path).map_or_else(
                    || " ".to_owned(),
                    |owner| format!(" for environment `{}` ", owner.environment),
                );
                let recovery = read_owner(&path).map_or_else(
                    || " Run `repobox stack down --force` to release it.".to_owned(),
                    |owner| {
                        format!(
                            " Run `repobox stack down --environment {} --force` to release it.",
                            owner.environment
                        )
                    },
                );
                Err(StackErrorCode::HostedCheckoutLockHeld.error(format!(
                    "another hosted Modal launch{held_by}already holds the checkout lock for this worktree ({}).{recovery}",
                    path.display()
                )))
            }
            Err(error) => Err(lock_io(error)),
        }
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

    pub fn release_checkout(paths: &RepoboxPaths, checkout: &Path) -> Result<()> {
        remove_lock_file(&lock_path(paths, checkout))
    }

    /// Release the checkout lock only when this environment owns it.
    ///
    /// Returns whether a lock file was removed. A teardown scoped to another
    /// environment leaves a live launch's lock alone: releasing it would let a
    /// second `stack up` from the same checkout take out a second billed
    /// sandbox, which ADR 0001:413 forbids.
    pub fn release_checkout_owned_by(
        paths: &RepoboxPaths,
        checkout: &Path,
        environment: &str,
    ) -> Result<bool> {
        if !Self::is_held_by(paths, checkout, environment) {
            return Ok(false);
        }
        remove_lock_file(&lock_path(paths, checkout))?;
        Ok(true)
    }

    /// Whether a lock file exists for this checkout, launch record or not.
    pub fn is_held(paths: &RepoboxPaths, checkout: &Path) -> bool {
        lock_path(paths, checkout).exists()
    }

    /// Whether a lock exists for this checkout *and* this environment may clear
    /// it. A lock written before ownership was recorded (or one whose body is
    /// unreadable) has no owner and stays clearable by any environment, so the
    /// stranded-lock recovery ADR 0001 §8 requires keeps working across the
    /// upgrade.
    pub fn is_held_by(paths: &RepoboxPaths, checkout: &Path, environment: &str) -> bool {
        let path = lock_path(paths, checkout);
        if !path.exists() {
            return false;
        }
        read_owner(&path).is_none_or(|owner| owner.environment == environment)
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
