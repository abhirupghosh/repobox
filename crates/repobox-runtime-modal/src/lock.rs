use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};
use sha2::{Digest, Sha256};

#[derive(Debug)]
pub struct CheckoutLock {
    path: PathBuf,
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
            Ok(_) => Ok(Self { path }),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(StackErrorCode::HostedCheckoutLockHeld.error(
                    "another hosted Modal launch already holds the checkout lock for this worktree",
                ))
            }
            Err(error) => Err(lock_io(error)),
        }
    }

    pub fn release(&self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(lock_io(error)),
        }
    }

    pub fn release_checkout(paths: &RepoboxPaths, checkout: &Path) -> Result<()> {
        match fs::remove_file(lock_path(paths, checkout)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(lock_io(error)),
        }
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
