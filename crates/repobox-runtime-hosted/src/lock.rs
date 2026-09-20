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
    /// Identifies this *instance* of the lock, not merely its owner.
    ///
    /// Ownership is not identity: two launches of the same environment from the
    /// same checkout produce locks that are indistinguishable by `environment`,
    /// so a stale remover re-validating ownership alone would happily unlink a
    /// replacement. The nonce is what a remover compares against the lock it
    /// believes it is removing. Absent on locks written before it shipped,
    /// which read as "not mine" and are therefore never unlinked by identity.
    #[serde(default)]
    pub nonce: String,
}

/// The identity of one published checkout lock, as a launch record carries it.
///
/// A hosted record is workspace+environment scoped; the lock that launch
/// published is *checkout* scoped and lives under a fingerprint of the checkout
/// path, which the record otherwise has no way to name. Two checkouts on one
/// machine routinely run the same environment, so a machine-wide reap that
/// matched locks by environment would release a live launch's lock — the exact
/// failure [`CheckoutLock::release_checkout_owned_by`] exists to prevent.
/// Carrying the fingerprint *and* the per-acquire nonce lets a reap release the
/// one lock its record published, through the same identity-checked removal
/// path `release` and `Drop` use.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckoutLockRef {
    /// File name of the lock under `{state_dir}/hosted/locks`. A hash of
    /// the canonical checkout path, so it names the lock without recording the
    /// checkout path itself.
    pub fingerprint: String,
    /// The nonce the publishing acquire wrote into the lock body.
    pub nonce: String,
}

impl CheckoutLockRef {
    /// The lock file this reference names, or `None` when it names none.
    ///
    /// A reference is only resolvable when both halves are intact: a
    /// fingerprint that is exactly the hex digest this module writes, and a
    /// non-empty nonce. Anything else — a truncated record, a hand-edited
    /// field, a `..` segment — resolves to nothing and therefore touches
    /// nothing, rather than being joined onto the locks directory.
    fn resolve(&self, paths: &RepoboxPaths) -> Option<PathBuf> {
        let fingerprint_is_a_digest = self.fingerprint.len() == FINGERPRINT_HEX_LEN
            && self
                .fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        (fingerprint_is_a_digest && !self.nonce.is_empty())
            .then(|| lock_file(paths, &self.fingerprint))
    }
}

/// Length of the hex SHA-256 digest [`lock_path`] names locks by.
const FINGERPRINT_HEX_LEN: usize = 64;

/// What a removal attempt found and did.
///
/// `stack down` reports this rather than a bare boolean, because "I did not
/// remove the lock" has several very different meanings and the agent's next
/// move depends on which one it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutLockRelease {
    /// No lock file was present.
    Absent,
    /// The lock this teardown owns was removed.
    Released,
    /// A lock is present and another environment owns it; left alone.
    ForeignOwner,
    /// A lock is present whose owner could not be read; only `--force` clears
    /// it, so an unforced teardown left it alone.
    OwnerUnknown,
    /// A *newer* launch re-acquired the checkout while this teardown was in
    /// flight. The lock now present is not the one this teardown set out to
    /// remove, so it was left alone: unlinking it would strip the exclusion
    /// from a launch that is running right now.
    Superseded,
}

impl CheckoutLockRelease {
    /// The stable token reported on the `hosted_checkout_lock` event.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Released => "released",
            Self::ForeignOwner => "foreign_owner",
            Self::OwnerUnknown => "owner_unknown",
            Self::Superseded => "superseded",
        }
    }

    /// Whether a lock file was actually unlinked.
    pub fn removed(self) -> bool {
        self == Self::Released
    }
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
    /// The nonce this guard published. Every removal this guard performs is
    /// conditional on the on-disk lock still carrying it.
    nonce: String,
}

impl CheckoutLock {
    pub fn acquire(paths: &RepoboxPaths, checkout: &Path, environment: &str) -> Result<Self> {
        Self::try_acquire(paths, checkout, environment)?
            .ok_or_else(|| Self::held_error(&lock_path(paths, checkout)))
    }

    /// Acquire, reclaiming the lock a *completed* launch of ours retained.
    ///
    /// `acquire` alone is correct for a runtime whose `stack up` always creates:
    /// the retained lock is what stops a second launch billing a second sandbox.
    /// It is wrong for a runtime whose `stack up` **resumes**. A Daytona sandbox
    /// is long-lived per worktree and auto-stops after an idle hour without
    /// telling anyone; the next `stack up --runtime daytona` is supposed to
    /// start that same sandbox, but the lock the first launch retained is still
    /// on disk, so the resume was refused `hosted_checkout_lock_held` before it
    /// could read the record. The advertised resume flow needed a `stack down`
    /// first, purely to unlock — which is not a workaround an operator should
    /// have to know, and `stack down --delete` a keystroke away from it.
    ///
    /// `recorded` is the `checkout_lock` of the launch record this caller
    /// already decided it is resuming. The reclaim happens only when the lock on
    /// disk is **exactly** the lock that record names, nonce included, and it
    /// goes through `remove_if_mine` — the same nonce-checked critical section
    /// every other removal uses — so the module still has one removal path.
    ///
    /// Why that predicate is safe against a concurrent launch. A launch that is
    /// still running holds a nonce no *resumable* record names: a create stamps
    /// its reservation before calling the control plane, but a reservation has
    /// no `sandbox_id`, so no caller offers it here; and a resume publishes a
    /// fresh nonce and only writes it into the record once the sandbox is back.
    /// The caller therefore reads the record before acquiring, which is what
    /// keeps the offered nonce one launch behind a live one. The residual
    /// window — a second `stack up` that reads the record in the moment between
    /// a successful resume's record write and its process exiting — costs a
    /// duplicate *resume*, which is idempotent, and never a duplicate create.
    pub fn acquire_reclaiming(
        paths: &RepoboxPaths,
        checkout: &Path,
        environment: &str,
        recorded: Option<&CheckoutLockRef>,
    ) -> Result<Self> {
        if let Some(lock) = Self::try_acquire(paths, checkout, environment)? {
            return Ok(lock);
        }
        let path = lock_path(paths, checkout);
        let reclaimable = recorded
            .filter(|reference| reference.resolve(paths).as_deref() == Some(path.as_path()));
        if let Some(reference) = reclaimable
            && remove_if_mine(&path, &reference.nonce, None)?.removed()
            && let Some(lock) = Self::try_acquire(paths, checkout, environment)?
        {
            return Ok(lock);
        }
        Err(Self::held_error(&path))
    }

    /// The acquire itself. `Ok(None)` is "somebody else holds it" and is the
    /// only outcome the two public entry points treat differently.
    fn try_acquire(
        paths: &RepoboxPaths,
        checkout: &Path,
        environment: &str,
    ) -> Result<Option<Self>> {
        let path = lock_path(paths, checkout);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(lock_io)?;
        }
        let nonce = uuid::Uuid::new_v4().to_string();
        let owner = CheckoutLockOwner {
            environment: environment.to_owned(),
            acquired_at: chrono::Utc::now().to_rfc3339(),
            nonce: nonce.clone(),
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
            Ok(()) => Ok(Some(Self {
                path,
                armed: true,
                nonce,
            })),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(None),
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
            "another hosted launch{held_by}already holds the checkout lock for this worktree ({}).{recovery}",
            path.display()
        ))
    }

    /// Release now. Consuming the guard also disarms the drop-time release, so a
    /// later `acquire` for the same checkout cannot be clobbered by this guard.
    ///
    /// Removal is conditional on the lock still being *this* lock: see
    /// `remove_if_mine`.
    pub fn release(mut self) -> Result<()> {
        self.armed = false;
        remove_if_mine(&self.path, &self.nonce, None).map(|_| ())
    }

    /// Hand the lock to a launched sandbox: the file outlives this guard and is
    /// cleared by `stack down`.
    pub fn retain(mut self) {
        self.armed = false;
    }

    /// `retain`, returning the nonce it published, so a test can assert which
    /// lock instance survived an interleaving.
    #[cfg(test)]
    fn into_nonce(mut self) -> String {
        self.armed = false;
        std::mem::take(&mut self.nonce)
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
    ) -> Result<CheckoutLockRelease> {
        Self::release_checkout_owned_by_hooked(paths, checkout, environment, force, None)
    }

    /// `release_checkout_owned_by`, with a seam that runs *inside* the removal
    /// guard between the ownership decision and the unlink. Only the tests use
    /// it, to drive the interleaving the guard exists to prevent.
    fn release_checkout_owned_by_hooked(
        paths: &RepoboxPaths,
        checkout: &Path,
        environment: &str,
        force: bool,
        hook: Option<&dyn Fn()>,
    ) -> Result<CheckoutLockRelease> {
        let path = lock_path(paths, checkout);
        with_removal_guard(&path, || {
            // Decide and unlink inside one critical section. Re-reading here is
            // the point: the value any caller sampled before taking the guard
            // may already be stale.
            let decided = read_owner_state(&path);
            let expected_nonce = match &decided {
                CheckoutLockState::Absent => return Ok(CheckoutLockRelease::Absent),
                CheckoutLockState::HeldBy(owner) => {
                    if owner.environment != environment {
                        return Ok(CheckoutLockRelease::ForeignOwner);
                    }
                    owner.nonce.clone()
                }
                CheckoutLockState::HeldByUnknown => {
                    if !force {
                        return Ok(CheckoutLockRelease::OwnerUnknown);
                    }
                    String::new()
                }
            };

            if let Some(hook) = hook {
                hook();
            }

            // Even holding the guard, confirm the file about to be unlinked is
            // still the one just decided on. The guard serializes *repobox*
            // removers; it cannot stop a stale pre-fix binary, an `rm`, or a
            // crash-and-relaunch from swapping the file underneath. Comparing
            // the nonce makes the unlink an identity operation rather than a
            // pathname operation, which is the property that actually matters.
            match read_owner_state(&path) {
                CheckoutLockState::Absent => Ok(CheckoutLockRelease::Absent),
                CheckoutLockState::HeldByUnknown => {
                    if force && expected_nonce.is_empty() {
                        remove_lock_file(&path)?;
                        Ok(CheckoutLockRelease::Released)
                    } else {
                        Ok(CheckoutLockRelease::Superseded)
                    }
                }
                CheckoutLockState::HeldBy(owner) => {
                    if owner.environment == environment && owner.nonce == expected_nonce {
                        remove_lock_file(&path)?;
                        Ok(CheckoutLockRelease::Released)
                    } else {
                        // A newer launch owns the checkout now. Leave it.
                        Ok(CheckoutLockRelease::Superseded)
                    }
                }
            }
        })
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

    /// The identity of the lock this guard published, for a launch record.
    ///
    /// Recorded at reservation time — before `Sandbox.create` returns — so a
    /// launch that dies mid-create still leaves a record that names its lock.
    /// That record is the only handle a later reap has on both.
    pub fn identity(&self) -> CheckoutLockRef {
        CheckoutLockRef {
            fingerprint: self
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned(),
            nonce: self.nonce.clone(),
        }
    }

    /// Release the lock a launch record names, if it is still that same lock.
    ///
    /// This is the machine-wide reap's only way to a lock: it delegates to
    /// `remove_if_mine`, the same nonce-checked critical section `release`
    /// and `Drop` use, so there is exactly one removal path in this module and
    /// a reap can never unlink a replacement lock by pathname.
    ///
    /// `Ok(None)` means the reference named no resolvable lock — a truncated or
    /// hand-edited `checkout_lock`, or a record written before the field
    /// shipped. Nothing was read and nothing was touched, which is the only
    /// safe answer: a reference that cannot be trusted to identify a lock must
    /// not be allowed to delete one.
    pub fn release_recorded(
        paths: &RepoboxPaths,
        reference: &CheckoutLockRef,
    ) -> Result<Option<CheckoutLockRelease>> {
        let Some(path) = reference.resolve(paths) else {
            return Ok(None);
        };
        remove_if_mine(&path, &reference.nonce, None).map(Some)
    }
}

impl Drop for CheckoutLock {
    fn drop(&mut self) {
        if self.armed {
            // Identity-checked, exactly like `release`: between this guard's
            // acquire and this drop, a `down --force` can have removed our lock
            // and a *new* launch can have taken the checkout. Unlinking by
            // pathname here would strip that launch's exclusion.
            let _ = remove_if_mine(&self.path, &self.nonce, None);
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

/// The sibling file whose advisory lock serializes removers of `path`.
///
/// Deliberately a *separate*, never-unlinked file. Locking the lock file itself
/// would reintroduce the same bug one level down: two processes can hold flocks
/// on two different inodes that briefly share one pathname, so a guard that can
/// be unlinked guards nothing. This one is created on demand and then left in
/// place forever; it holds no data and its existence means nothing.
fn guard_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".guard");
    path.with_file_name(name)
}

/// Run `action` while holding the removal guard for `path`.
///
/// Advisory locking is sufficient because every process that mutates a checkout
/// lock is a repobox process. `File::lock` blocks until the guard is available
/// and is released when the handle drops, including on panic and on process
/// death, so a crashed remover cannot wedge the checkout.
fn with_removal_guard<T>(path: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(lock_io)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let guard = options.open(guard_path(path)).map_err(lock_io)?;
    guard.lock().map_err(lock_io)?;
    let outcome = action();
    // Explicit for readability; dropping the handle would also release it.
    let _ = guard.unlock();
    outcome
}

/// Unlink `path` only if it still carries `nonce` — that is, only if it is
/// still the same lock the caller acquired.
///
/// This is the `release`/`Drop` half of the removal contract. A guard object
/// outlives the decision that created it: between `acquire` and this call, a
/// `stack down --force` can clear the lock and a *new* launch can take the
/// checkout. The replacement can even name the same environment, so ownership
/// is not enough to tell the two apart — only the nonce is.
///
/// An empty stored nonce (a lock written before nonces shipped) never matches,
/// so such a lock is left for `stack down` rather than removed by identity.
fn remove_if_mine(
    path: &Path,
    nonce: &str,
    hook: Option<&dyn Fn()>,
) -> Result<CheckoutLockRelease> {
    with_removal_guard(path, || {
        if let Some(hook) = hook {
            hook();
        }
        match read_owner_state(path) {
            CheckoutLockState::Absent => Ok(CheckoutLockRelease::Absent),
            CheckoutLockState::HeldByUnknown => Ok(CheckoutLockRelease::Superseded),
            CheckoutLockState::HeldBy(owner) => {
                if !nonce.is_empty() && owner.nonce == nonce {
                    remove_lock_file(path)?;
                    Ok(CheckoutLockRelease::Released)
                } else {
                    Ok(CheckoutLockRelease::Superseded)
                }
            }
        }
    })
}

/// [`CheckoutLock::state`] against an already-resolved lock path.
fn read_owner_state(path: &Path) -> CheckoutLockState {
    if !path.exists() {
        return CheckoutLockState::Absent;
    }
    read_owner(path).map_or(CheckoutLockState::HeldByUnknown, CheckoutLockState::HeldBy)
}

fn remove_lock_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(lock_io(error)),
    }
}

/// `{state_dir}/hosted/locks` — provider-free, one lock per checkout.
///
/// The lock is keyed on a realpath fingerprint of the *worktree*, not on a
/// provider: two runtimes launching from one checkout is exactly the
/// concurrency it exists to forbid, so a second per-provider lock directory
/// would silently permit it.
fn locks_dir(paths: &RepoboxPaths) -> PathBuf {
    paths.state_dir.join("hosted").join("locks")
}

/// Where locks lived before the relocation: `{state_dir}/hosted/modal/locks`.
fn legacy_locks_dir(paths: &RepoboxPaths) -> PathBuf {
    paths.state_dir.join("hosted").join("modal").join("locks")
}

/// The file a lock with this fingerprint occupies *right now*.
///
/// A lock already published under the old provider-scoped path belongs to a
/// launch that may still be running, and moving it out from under that launch
/// would let the next `stack up` bill a second sandbox. So every reader —
/// `is_held`, `state`, `path_for`, a record's `CheckoutLockRef`, and `acquire`
/// itself — prefers the old path while a file is sitting there, and the
/// relocation happens on the next successful acquire, which by definition runs
/// only once no lock is held at either path.
fn lock_file(paths: &RepoboxPaths, fingerprint: &str) -> PathBuf {
    let legacy = legacy_locks_dir(paths).join(fingerprint);
    if legacy.exists() {
        legacy
    } else {
        locks_dir(paths).join(fingerprint)
    }
}

fn lock_path(paths: &RepoboxPaths, checkout: &Path) -> PathBuf {
    let canonical = fs::canonicalize(checkout).unwrap_or_else(|_| checkout.to_path_buf());
    lock_file(
        paths,
        &hex::encode(Sha256::digest(canonical.to_string_lossy().as_bytes())),
    )
}

fn lock_io(error: io::Error) -> RepoboxError {
    if error.kind() == io::ErrorKind::PermissionDenied {
        StackErrorCode::HostedRecordPermission
            .error(format!("could not write the hosted checkout lock: {error}"))
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CheckoutLock, CheckoutLockRelease, guard_path, legacy_locks_dir, lock_path, locks_dir,
        read_owner,
    };
    use repobox_core::paths::RepoboxPaths;
    use repobox_core::stack_errors::StackErrorCode;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn paths(root: &Path) -> RepoboxPaths {
        RepoboxPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        }
    }

    fn fixture() -> (tempfile::TempDir, RepoboxPaths, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        let paths = paths(directory.path());
        (directory, paths, checkout)
    }

    /// Publish a lock at the pre-relocation `hosted/modal/locks` path, the way
    /// a launch from a build before PR2 left it.
    fn seed_legacy_lock(paths: &RepoboxPaths, checkout: &Path, environment: &str) -> PathBuf {
        let current = lock_path(paths, checkout);
        let fingerprint = current.file_name().unwrap().to_owned();
        CheckoutLock::acquire(paths, checkout, environment)
            .expect("acquire at the current path")
            .retain();
        let legacy = legacy_locks_dir(paths).join(&fingerprint);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::rename(locks_dir(paths).join(&fingerprint), &legacy).unwrap();
        legacy
    }

    /// The bug Greptile found on PR 295: a Daytona sandbox auto-stops after an
    /// idle hour, and the next `stack up --runtime daytona` is meant to resume
    /// it — but the lock the first launch retained was still there, so the
    /// resume was refused `hosted_checkout_lock_held` before it could even read
    /// the record. Plain `acquire` still refuses, which is the Modal contract;
    /// `acquire_reclaiming` given the record's own lock reference takes it back.
    #[test]
    fn a_resume_reclaims_the_lock_its_own_previous_launch_retained() {
        let (_directory, paths, checkout) = fixture();
        let first = CheckoutLock::acquire(&paths, &checkout, "feature/one").expect("first acquire");
        let recorded = first.identity();
        first.retain();

        let refused = CheckoutLock::acquire(&paths, &checkout, "feature/one")
            .expect_err("a retained lock still refuses a plain acquire");
        assert_eq!(refused.code, StackErrorCode::HostedCheckoutLockHeld.code());

        let resumed =
            CheckoutLock::acquire_reclaiming(&paths, &checkout, "feature/one", Some(&recorded))
                .expect("the resume reclaims the lock its own record names");
        assert_ne!(
            resumed.identity().nonce,
            recorded.nonce,
            "the reclaim republishes a fresh nonce; reusing the old one would let \
             a teardown for the previous launch release this one"
        );
        assert_eq!(
            read_owner(&lock_path(&paths, &checkout))
                .expect("owner")
                .nonce,
            resumed.identity().nonce,
            "the on-disk lock is the new one"
        );
    }

    /// The reclaim is not "resume may always take the lock". It is keyed on the
    /// exact nonce the record names, which is what keeps a launch that is still
    /// running safe: its nonce is not yet in any resumable record.
    #[test]
    fn a_reclaim_refuses_every_lock_the_record_does_not_name() {
        let (_directory, paths, checkout) = fixture();
        let live = CheckoutLock::acquire(&paths, &checkout, "feature/one").expect("acquire");
        let live_nonce = live.identity().nonce.clone();
        let mut stale = live.identity();
        // Derived from the live one rather than written as a literal, so the
        // test says "some other launch's nonce" rather than naming a constant
        // a reader has to check is different.
        stale.nonce = format!("{live_nonce}-from-an-earlier-launch");
        live.retain();

        for recorded in [None, Some(&stale)] {
            let refused =
                CheckoutLock::acquire_reclaiming(&paths, &checkout, "feature/one", recorded)
                    .expect_err("a lock the record does not name is not reclaimable");
            assert_eq!(refused.code, StackErrorCode::HostedCheckoutLockHeld.code());
        }
        assert_eq!(
            read_owner(&lock_path(&paths, &checkout))
                .expect("the lock survived every refused reclaim")
                .nonce,
            live_nonce,
        );
    }

    /// A reference whose fingerprint names a *different* checkout must not
    /// reach this checkout's lock. `resolve` already refuses to join a
    /// malformed fingerprint onto the locks directory; this pins that the
    /// reclaim compares the resolved path rather than trusting the nonce alone.
    #[test]
    fn a_reclaim_refuses_a_reference_fingerprinted_for_another_checkout() {
        let (directory, paths, checkout) = fixture();
        let other = directory.path().join("other-checkout");
        fs::create_dir_all(&other).unwrap();

        let here = CheckoutLock::acquire(&paths, &checkout, "feature/one").expect("acquire here");
        let mut foreign = here.identity();
        foreign.fingerprint = lock_path(&paths, &other)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        here.retain();

        let refused =
            CheckoutLock::acquire_reclaiming(&paths, &checkout, "feature/one", Some(&foreign))
                .expect_err("a reference for another checkout reclaims nothing");
        assert_eq!(refused.code, StackErrorCode::HostedCheckoutLockHeld.code());
        assert!(
            lock_path(&paths, &checkout).exists(),
            "the lock this checkout holds is untouched"
        );
    }

    /// A developer with a live Modal launch must not lose its lock to the
    /// relocation: every reader follows the old path while a file sits there.
    #[test]
    fn a_lock_at_the_old_provider_path_is_still_the_lock() {
        let (_directory, paths, checkout) = fixture();
        let legacy = seed_legacy_lock(&paths, &checkout, "feature/one");

        assert_eq!(lock_path(&paths, &checkout), legacy);
        assert!(CheckoutLock::is_held(&paths, &checkout));
        assert!(CheckoutLock::is_held_by(&paths, &checkout, "feature/one"));
        assert!(!CheckoutLock::owner_unknown(&paths, &checkout));
        assert_eq!(CheckoutLock::path_for(&paths, &checkout), legacy);
        // And it still excludes a second launch, which is the whole point.
        assert_eq!(
            CheckoutLock::acquire(&paths, &checkout, "feature/two")
                .unwrap_err()
                .code,
            StackErrorCode::HostedCheckoutLockHeld.code()
        );
    }

    /// The relocation happens on the next successful acquire — which by
    /// definition runs only once no lock is held at either path, so it never
    /// moves a lock out from under a launch that is still running.
    #[test]
    fn releasing_an_old_lock_migrates_the_next_acquire_to_the_new_path() {
        let (_directory, paths, checkout) = fixture();
        let legacy = seed_legacy_lock(&paths, &checkout, "feature/one");

        assert_eq!(
            CheckoutLock::release_checkout_owned_by(&paths, &checkout, "feature/one", false)
                .unwrap(),
            CheckoutLockRelease::Released
        );
        assert!(!legacy.exists());

        let migrated = CheckoutLock::acquire(&paths, &checkout, "feature/two").expect("acquire");
        let path = lock_path(&paths, &checkout);
        assert_eq!(path.parent().unwrap(), locks_dir(&paths));
        assert!(read_owner(&path).is_some_and(|owner| owner.environment == "feature/two"));
        migrated.release().unwrap();
    }

    /// A record written before the relocation names its lock by fingerprint
    /// alone, so the reap has to resolve it against the old path too.
    #[test]
    fn a_recorded_reference_resolves_to_the_old_path() {
        let (_directory, paths, checkout) = fixture();
        let legacy = seed_legacy_lock(&paths, &checkout, "feature/one");
        let nonce = read_owner(&legacy).unwrap().nonce;
        let reference = super::CheckoutLockRef {
            fingerprint: legacy.file_name().unwrap().to_str().unwrap().to_owned(),
            nonce,
        };

        assert_eq!(reference.resolve(&paths), Some(legacy.clone()));
        assert_eq!(
            CheckoutLock::release_recorded(&paths, &reference).unwrap(),
            Some(CheckoutLockRelease::Released)
        );
        assert!(!legacy.exists());
    }

    /// With no legacy lock present, a lock is published under the
    /// provider-free directory — one lock per checkout, whichever runtime
    /// takes it out.
    #[test]
    fn a_new_lock_is_published_under_the_provider_free_directory() {
        let (_directory, paths, checkout) = fixture();
        let lock = CheckoutLock::acquire(&paths, &checkout, "feature/one").expect("acquire");
        assert_eq!(
            lock_path(&paths, &checkout).parent().unwrap(),
            locks_dir(&paths)
        );
        assert!(!legacy_locks_dir(&paths).exists());
        lock.release().unwrap();
    }

    /// Simulate the actor the guard cannot serialize — a stale pre-fix binary,
    /// an `rm`, a crash-and-relaunch — replacing the lock with a *new* one.
    fn replace_lock_out_of_band(
        paths: &RepoboxPaths,
        checkout: &Path,
        environment: &str,
    ) -> String {
        let path = lock_path(paths, checkout);
        fs::remove_file(&path).unwrap();
        CheckoutLock::acquire(paths, checkout, environment)
            .expect("replacement acquire")
            .into_nonce()
    }

    /// The exact interleaving Greptile described: a same-environment teardown
    /// validates the lock, stalls, the lock is replaced by a newer launch, and
    /// the stalled remover resumes. It must not unlink the replacement.
    ///
    /// The hook runs inside the removal guard, between the ownership decision
    /// and the unlink — the window that used to be a plain unlink-by-pathname.
    #[test]
    fn a_stalled_teardown_does_not_unlink_a_replacement_lock() {
        let (_directory, paths, checkout) = fixture();
        CheckoutLock::acquire(&paths, &checkout, "feature/modal")
            .expect("first lock")
            .retain();

        let replacement_nonce = std::cell::RefCell::new(String::new());
        let outcome = CheckoutLock::release_checkout_owned_by_hooked(
            &paths,
            &checkout,
            "feature/modal",
            false,
            Some(&|| {
                *replacement_nonce.borrow_mut() =
                    replace_lock_out_of_band(&paths, &checkout, "feature/modal");
            }),
        )
        .expect("stalled release");

        assert_eq!(
            outcome,
            CheckoutLockRelease::Superseded,
            "the stalled teardown must report that a newer launch owns the checkout"
        );
        assert!(
            CheckoutLock::is_held(&paths, &checkout),
            "the replacement lock must survive the stalled teardown"
        );
        assert_eq!(
            read_owner(&lock_path(&paths, &checkout))
                .expect("replacement owner")
                .nonce,
            *replacement_nonce.borrow(),
            "the surviving lock must be the replacement, not a resurrected original"
        );
    }

    /// Same interleaving, same environment, but through the RAII drop rather
    /// than an explicit teardown. This is the path where ownership alone can
    /// never tell the two locks apart: both say `feature/modal`.
    #[test]
    fn a_stale_guard_drop_does_not_unlink_a_replacement_lock() {
        let (_directory, paths, checkout) = fixture();
        let stale = CheckoutLock::acquire(&paths, &checkout, "feature/modal").expect("first lock");

        // `down --force` clears it, then a new launch takes the checkout.
        let replacement_nonce = replace_lock_out_of_band(&paths, &checkout, "feature/modal");

        drop(stale);

        assert!(
            CheckoutLock::is_held(&paths, &checkout),
            "dropping a superseded guard must not unlink the live launch's lock"
        );
        assert_eq!(
            read_owner(&lock_path(&paths, &checkout))
                .expect("replacement owner")
                .nonce,
            replacement_nonce
        );
    }

    /// Negative control for both tests above: with the pre-fix behaviour —
    /// unlink by pathname, no identity check — the same interleavings destroy
    /// the replacement every time.
    #[test]
    fn unlink_by_pathname_destroys_the_replacement_negative_control() {
        let mut destroyed_by_stalled_teardown = 0_u32;
        let mut destroyed_by_stale_drop = 0_u32;
        let rounds = 25;

        for _ in 0..rounds {
            // Stalled-teardown shape.
            let (_directory, paths, checkout) = fixture();
            CheckoutLock::acquire(&paths, &checkout, "feature/modal")
                .expect("first lock")
                .retain();
            let path = lock_path(&paths, &checkout);
            // Pre-fix `release_checkout_owned_by`: decide, then unlink the
            // pathname with no re-validation.
            let clearable =
                read_owner(&path).is_some_and(|owner| owner.environment == "feature/modal");
            replace_lock_out_of_band(&paths, &checkout, "feature/modal");
            if clearable {
                let _ = fs::remove_file(&path);
            }
            if !path.exists() {
                destroyed_by_stalled_teardown += 1;
            }

            // Stale-drop shape: pre-fix `Drop` unlinked unconditionally.
            let (_directory, paths, checkout) = fixture();
            CheckoutLock::acquire(&paths, &checkout, "feature/modal")
                .expect("first lock")
                .retain();
            let path = lock_path(&paths, &checkout);
            replace_lock_out_of_band(&paths, &checkout, "feature/modal");
            let _ = fs::remove_file(&path);
            if !path.exists() {
                destroyed_by_stale_drop += 1;
            }
        }

        assert_eq!(
            (destroyed_by_stalled_teardown, destroyed_by_stale_drop),
            (rounds, rounds),
            "the pre-fix behaviour must destroy the replacement every time, or these tests prove nothing"
        );
    }

    /// The guard is a separate, never-unlinked file. Locking the lock file
    /// itself would reintroduce the same bug one level down.
    #[test]
    fn the_removal_guard_is_a_separate_file_that_outlives_the_lock() {
        let (_directory, paths, checkout) = fixture();
        let path = lock_path(&paths, &checkout);
        CheckoutLock::acquire(&paths, &checkout, "feature/modal")
            .expect("lock")
            .release()
            .expect("release");

        assert!(!path.exists(), "the lock itself is gone");
        assert_ne!(guard_path(&path), path, "the guard must not be the lock");
        assert!(
            guard_path(&path).exists(),
            "the guard must outlive the lock it serializes"
        );
    }

    /// Acquire does not take the removal guard, and does not need to: the
    /// `hard_link` publication cannot replace an existing lock, so it can never
    /// invalidate a remover's in-guard decision. Proven by acquiring while a
    /// removal guard is held.
    #[test]
    fn acquire_does_not_need_the_removal_guard() {
        let (_directory, paths, checkout) = fixture();
        let path = lock_path(&paths, &checkout);
        let outcome = super::with_removal_guard(&path, || {
            // Inside the critical section, a launch may still take the lock.
            let acquired = CheckoutLock::acquire(&paths, &checkout, "feature/modal");
            assert!(acquired.is_ok(), "acquire must not deadlock on the guard");
            acquired.expect("acquire").retain();
            Ok(())
        });
        assert!(outcome.is_ok());
        assert!(CheckoutLock::is_held(&paths, &checkout));
    }
}
