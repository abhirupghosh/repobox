use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};
use sha2::{Digest, Sha256};

/// RAII guard over the per-checkout hosted launch lock.
///
/// ADR 0001 §8: "Release the checkout lock on down or failed create." The guard
/// releases on drop so that *every* early return between `acquire` and a proven
/// launch — including `?` on an error nobody anticipated — frees the checkout.
/// A launch that actually produced a sandbox calls [`CheckoutLock::retain`] to
/// hand the lock over to the sandbox's lifetime; `stack down` then clears it
/// through [`CheckoutLock::release_checkout`].
#[derive(Debug)]
pub struct CheckoutLock {
    path: PathBuf,
    armed: bool,
}

impl CheckoutLock {
    pub fn acquire(paths: &RepoboxPaths, checkout: &Path) -> Result<Self> {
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
            Ok(_) => Ok(Self { path, armed: true }),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(StackErrorCode::HostedCheckoutLockHeld.error(format!(
                    "another hosted Modal launch already holds the checkout lock for this worktree ({})",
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

    /// Whether a lock file exists for this checkout, launch record or not.
    pub fn is_held(paths: &RepoboxPaths, checkout: &Path) -> bool {
        lock_path(paths, checkout).exists()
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
