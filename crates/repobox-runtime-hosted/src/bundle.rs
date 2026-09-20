//! Host-side `git bundle` capture of a dirty worktree.
//!
//! A hosted sandbox needs the developer's *uncommitted* tree, and it needs it
//! as a real repository: `git rev-parse HEAD` has to answer, the frontend
//! release stamper reads it, and an agent inside the sandbox expects
//! `git diff` to mean something. A tarball gives none of that and needs a
//! hand-rolled deletion manifest to re-sync; a bundle gives all of it, and
//! re-sync is `git fetch`.
//!
//! The cost is that a bundle carries only *committed* content, so this module
//! manufactures a commit for the dirty tree — without touching the user's
//! repository at all. A side `GIT_DIR` whose `objects/info/alternates` points
//! back at the real object store, a side `GIT_INDEX_FILE`, and `commit-tree`,
//! which writes no reflog and moves no ref. The user's index, `HEAD`, refs,
//! reflog and object count are byte-identical afterwards; the tests assert it.
//!
//! Three corrections from the live probe run (`11-risk-probes.md`, experiment
//! 2) are load-bearing, each documented where it is applied: the `git add -A`
//! exit-1 wart ([`filter_excludes`]), the `git bundle verify` exit code that
//! is 1 rather than 64 ([`APPLY_PREREQUISITE_MISSING`]), and the fetch that
//! cannot target the checked-out `snap` branch ([`apply_script`]). A fourth
//! correction, found by this module's own tests, is in [`reparent`].

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use repobox_core::RepoboxError;
use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;

use crate::ignore::IGNORE_PATTERNS;

/// The error code every bundle refusal carries.
///
/// Read from the catalog rather than spelled again here: the sync that wired
/// this module into `stack up` made the code user-facing, and a second literal
/// would be a second source of truth for a string an agent branches on.
pub const BUNDLE_ERROR_CODE: &str = StackErrorCode::HostedBundleFailed.code();

/// The single ref every bundle carries. Named, because `git bundle create`
/// refuses a raw sha with `fatal: Refusing to create empty bundle.`
pub const SNAPSHOT_REF: &str = "refs/heads/snap";

/// [`apply_script`] exit code meaning "the sandbox lacks the prerequisite".
/// The host's whole recovery is to rebuild standalone and retry once; there is
/// no state to reconcile.
pub const APPLY_PREREQUISITE_MISSING: i32 = 64;

/// [`apply_script`] exit code for a verify that failed for any *other* reason.
/// Separate on purpose: raw `git bundle verify` returns 1 for both, and
/// collapsing them would misclassify "not a repository" as a stale
/// prerequisite and re-send 46 MiB.
pub const APPLY_VERIFY_FAILED: i32 = 65;

/// Prefix of the one line [`apply_script`] prints for the caller to parse.
/// Daytona's `process.exec` interleaves stdout and stderr with no separator,
/// so the landed commit has to be greppable rather than positional.
///
/// The line is `<marker> <repo> <head> <mode>`, where `mode` is `clone` or
/// `fetch`. The mode is printed rather than inferred because the only other
/// way to learn it is a second round trip that stats `<dest>/.git` before the
/// apply, and a caller that guessed it from the bundle's shape would be wrong
/// for exactly the case worth reporting: a thin bundle that the sandbox
/// rejected and a standalone retry then cloned.
pub const APPLY_HEAD_MARKER: &str = "repobox-bundle-head";

/// The sandbox's interactive user. `process.exec` runs as root, so a checkout
/// it creates lands `root:root` and the web terminal's `daytona` user gets
/// `fatal: detected dubious ownership` — measured, not theorised.
///
/// Public because the apply script is not the only thing that has to know it:
/// a file the sync uploads *after* the apply lands outside the chown below,
/// and the sync repairs its ownership with this same name.
pub const SANDBOX_USER: &str = "daytona";

/// The stderr text that distinguishes a missing prerequisite from every other
/// `git bundle verify` failure.
const PREREQUISITE_MISSING: &str = "Repository lacks these prerequisite commits";

/// Identity and timestamps for the synthesised commit.
///
/// The identity is pinned so a host with no `user.email` does not fail with
/// `unable to auto-detect email address`. The *dates* are pinned so a snapshot
/// commit is a pure function of its tree, parent and message: re-snapshotting
/// an unchanged worktree then yields the identical id, which is what turns
/// "nothing changed since the last boot" into
/// [`BundleError::NothingToTransfer`] rather than an apply that ships a new
/// commit with old content. The epoch is the honest date for a machine-made
/// commit: it carries no information a caller should trust.
const SNAPSHOT_IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "repobox"),
    ("GIT_AUTHOR_EMAIL", "repobox@localhost"),
    ("GIT_AUTHOR_DATE", "1970-01-01T00:00:00Z"),
    ("GIT_COMMITTER_NAME", "repobox"),
    ("GIT_COMMITTER_EMAIL", "repobox@localhost"),
    ("GIT_COMMITTER_DATE", "1970-01-01T00:00:00Z"),
];

/// Every way this module refuses.
#[derive(Debug)]
pub enum BundleError {
    /// A git invocation exited non-zero for a reason that is not advisory.
    Git {
        argv: String,
        status: Option<i32>,
        stderr: String,
    },
    /// A filesystem operation failed, named by what it was trying to do.
    Io { context: String, source: String },
    /// The prerequisite is the snapshot commit itself: the sandbox already has
    /// this exact tree, and `git bundle create` would refuse an empty bundle.
    /// The caller's correct response is to skip the apply, not to retry.
    NothingToTransfer { commit: String },
    /// The snapshot store backing the commit is gone — swept, or on a
    /// `/tmp` that was cleared between the snapshot and the bundle.
    StoreGone { path: PathBuf },
}

impl BundleError {
    /// The stable code, identical for every variant: callers branch on the
    /// message or on the variant, never on a second code string.
    pub const fn code(&self) -> &'static str {
        BUNDLE_ERROR_CODE
    }

    fn io(context: impl Into<String>, source: &std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source: source.to_string(),
        }
    }
}

impl fmt::Display for BundleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git {
                argv,
                status,
                stderr,
            } => {
                let status = status.map_or_else(|| "signal".to_owned(), |code| code.to_string());
                write!(formatter, "`{argv}` exited {status}: {}", stderr.trim())
            }
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::NothingToTransfer { commit } => write!(
                formatter,
                "the sandbox is already at {commit}; there is nothing to bundle"
            ),
            Self::StoreGone { path } => write!(
                formatter,
                "the snapshot object store {} no longer exists",
                path.display()
            ),
        }
    }
}

impl std::error::Error for BundleError {}

impl From<BundleError> for RepoboxError {
    fn from(error: BundleError) -> Self {
        StackErrorCode::HostedBundleFailed.error(error.to_string())
    }
}

/// Shorthand for this module's fallible operations.
pub type BundleResult<T> = std::result::Result<T, BundleError>;

/// A side git directory holding every snapshot commit from one worktree.
///
/// Two things forced it. A commit must be *reachable by a refname* to be
/// bundled, and neither the objects nor the ref may land in the user's
/// repository, so writes need somewhere else to go — with
/// `objects/info/alternates` pointing at the real object store so reads still
/// reach the real packs.
///
/// And it has to be **durable**, which was not obvious. A thin bundle is
/// `^<prerequisite>..snap`, and git resolves `<prerequisite>` locally: the
/// host cannot exclude objects reachable from a commit it no longer has. After
/// a standalone boot that prerequisite is a parentless commit existing *only*
/// here, so a temp directory deleted at the end of a launch would make every
/// later boot standalone — 46 MiB instead of 5 MiB, forever. The store
/// persists, keyed by the worktree's real path exactly as the checkout lock
/// is, and is pruned by [`sweep_snapshot_stores`]. Nothing runs `git gc` here,
/// so an unreferenced snapshot commit stays resolvable.
#[derive(Debug)]
struct SnapshotStore {
    path: PathBuf,
}

impl SnapshotStore {
    /// `common` must come from `rev-parse --path-format=absolute
    /// --git-common-dir`: in a linked worktree `<root>/.git` is a *file*, and
    /// a naive `<root>/.git/objects` alternates path fails with
    /// `unable to normalize alternate object path` while silently producing a
    /// wrong bundle. Linked worktrees are the normal case here.
    fn open(base: &Path, root: &Path, common: &Path) -> BundleResult<Self> {
        let path = base.join(store_key(root));
        for directory in ["objects/info", "objects/pack", "refs/heads"] {
            fs::create_dir_all(path.join(directory))
                .map_err(|error| BundleError::io("create the snapshot store", &error))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        fs::write(path.join("HEAD"), format!("ref: {SNAPSHOT_REF}\n"))
            .map_err(|error| BundleError::io("write the snapshot store HEAD", &error))?;
        // Rewritten every open rather than written once: the store outlives a
        // launch, and a repository that moved would otherwise leave a dangling
        // alternate that fails at `read-tree` rather than here.
        fs::write(
            path.join("objects/info/alternates"),
            format!("{}\n", common.join("objects").display()),
        )
        .map_err(|error| BundleError::io("write the snapshot store alternates", &error))?;
        Ok(Self { path })
    }
}

/// One store per worktree, named by the same `sha256` of the real path the
/// checkout lock uses, so the two agree on what "the same checkout" means.
fn store_key(root: &Path) -> String {
    use sha2::{Digest as _, Sha256};
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    hex::encode(hasher.finalize())
}

/// A commit that represents the worktree as it is right now.
///
/// `commit` equals `head` exactly when the staged tree matches `HEAD`'s tree
/// after the ignore-pattern exclusions — a clean tree, or one dirty only in
/// excluded paths. That case is worth distinguishing because it makes the thin
/// bundle trivially small and keeps the sandbox's sha equal to the real one.
#[derive(Debug)]
pub struct SnapshotCommit {
    /// The commit to bundle.
    pub commit: String,
    /// The worktree's real `HEAD`, which is what `SANDBOX_GIT_SHA` should
    /// carry. Not always `commit`, and for a standalone bundle never the sha
    /// the sandbox lands on.
    pub head: String,
    /// `HEAD`'s branch, or `HEAD` when detached. Message material only.
    pub branch: String,
    /// Whether a commit had to be synthesised.
    pub tree_dirty: bool,
    /// The repository's short name, as passed to [`snapshot_commit`].
    pub name: String,
    /// The snapshot commit's message, reused verbatim when the standalone
    /// shape re-commits the same tree without a parent.
    pub message: String,
    store: SnapshotStore,
}

impl SnapshotCommit {
    /// The snapshot store holding this commit's objects.
    ///
    /// The commit is resolvable only through this directory — keeping it out
    /// of the user's repository is the point — so anything that reads it must
    /// pass this as `GIT_DIR`, and must do so before the store is swept.
    pub fn store(&self) -> &Path {
        &self.store.path
    }

    /// The spec for bundling this snapshot. `prerequisite` is the commit the
    /// sandbox is known to have, from the launch record's `synced_commits` and
    /// never a guess; `None` asks for the standalone shape.
    pub fn spec(&self, root: &Path, prerequisite: Option<String>) -> BundleSpec {
        BundleSpec {
            root: root.to_path_buf(),
            name: self.name.clone(),
            commit: self.commit.clone(),
            tree_dirty: self.tree_dirty,
            message: self.message.clone(),
            prerequisite,
            store: self.store().to_path_buf(),
        }
    }
}

/// What to bundle, and in which of the two shapes.
#[derive(Clone, Debug)]
pub struct BundleSpec {
    /// The worktree the snapshot was taken from. Reporting only.
    pub root: PathBuf,
    /// The repository's short name — `platform`, `neura-frontend` — used
    /// for the file name and for the apply script's marker line.
    pub name: String,
    /// The snapshot commit.
    pub commit: String,
    /// Carried through from [`SnapshotCommit`].
    pub tree_dirty: bool,
    /// The snapshot commit's message; the standalone shape reuses it.
    pub message: String,
    /// `Some` selects the thin shape, `None` the standalone one.
    pub prerequisite: Option<String>,
    /// The snapshot store holding `commit`'s objects, from
    /// [`SnapshotCommit::spec`].
    pub store: PathBuf,
}

/// Which of the two shapes a bundle was built in. There is no third: `git
/// bundle` has no `--depth`, and full history costs 332 MiB across the three
/// platform repositories for history nobody asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BundleShape {
    /// A parentless single-commit snapshot: ~46 MiB for all three repos, and
    /// the only shape that works against a sandbox with no prior history.
    /// Its commit sha is a snapshot identity, *not* the upstream `HEAD`.
    Standalone,
    /// `^prerequisite..snap`: ~5 MiB for all three repos, under half a second.
    /// The snapshot commit is re-parented onto the prerequisite when it does
    /// not already descend from it — see [`reparent`] for why skipping that
    /// produces a silently full-history bundle.
    Thin,
}

/// A bundle on disk, mode `0600`.
#[derive(Clone, Debug)]
pub struct BundleFile {
    pub path: PathBuf,
    pub bytes: u64,
    pub shape: BundleShape,
    /// The commit the sandbox lands on. For [`BundleShape::Standalone`] this
    /// is the orphan commit, not [`BundleSpec::commit`]. Record *this* as the
    /// next prerequisite.
    pub commit: String,
    pub prerequisite: Option<String>,
}

/// Where a provider's bundles live: beside its secret bundles under the cache
/// dir, so one sweep covers the directory.
pub fn bundle_directory(paths: &RepoboxPaths, provider: &str) -> PathBuf {
    paths
        .cache_dir
        .join("hosted")
        .join(provider)
        .join("bundles")
}

/// Where the durable snapshot stores live. Under the cache dir rather than the
/// state dir: losing one costs a larger bundle, never correctness.
pub fn snapshot_store_base(paths: &RepoboxPaths) -> PathBuf {
    paths.cache_dir.join("hosted").join("snapshots")
}

/// The fallback base for [`snapshot_commit`], which has no [`RepoboxPaths`].
fn default_snapshot_store_base() -> PathBuf {
    std::env::temp_dir().join("repobox-snapshots")
}

/// Capture the worktree at `root` as a commit, without touching it.
///
/// `name` is the repository's short name and appears only in the commit
/// message. See the module docs for why each of the four environment
/// overrides is load-bearing.
/// The worktree's real `HEAD`, as a 40-hex string.
///
/// Deliberately not the snapshot commit this module also mints. The snapshot
/// is a synthesis over a possibly dirty tree and is not a commit any operator
/// means; `SANDBOX_GIT_SHA` is build provenance, and a stamp naming a commit
/// that exists in no repository is worse than no stamp at all.
pub fn worktree_head(root: &Path) -> BundleResult<String> {
    git_capture(root, &[], &["rev-parse", "HEAD"])
}

pub fn snapshot_commit(root: &Path, name: &str) -> BundleResult<SnapshotCommit> {
    snapshot_commit_in(root, name, &default_snapshot_store_base())
}

/// [`snapshot_commit`] with the snapshot store's base directory named.
///
/// `stack up` passes [`snapshot_store_base`] so the store shares the cache
/// directory's lifetime; the two-argument form exists for callers that have no
/// [`RepoboxPaths`] and accept a `/tmp` store, whose loss costs a standalone
/// bundle rather than a failure.
pub fn snapshot_commit_in(root: &Path, name: &str, base: &Path) -> BundleResult<SnapshotCommit> {
    let common = PathBuf::from(git_capture(
        root,
        &[],
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let head = git_capture(root, &[], &["rev-parse", "HEAD"])?;
    let branch = git_capture(root, &[], &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let head_tree = git_capture(root, &[], &["rev-parse", &format!("{head}^{{tree}}")])?;

    let store = SnapshotStore::open(base, root, &common)?;
    let env = store_env(&store.path, root);

    git_capture(root, &env, &["read-tree", &head_tree])?;
    stage_worktree(root, &env)?;
    let tree = git_capture(root, &env, &["write-tree"])?;

    let message = snapshot_message(&branch, &head, tree != head_tree);
    if tree == head_tree {
        return Ok(SnapshotCommit {
            commit: head.clone(),
            head,
            branch,
            tree_dirty: false,
            name: name.to_owned(),
            message,
            store,
        });
    }
    let commit = git_capture(
        root,
        &env,
        &["commit-tree", &tree, "-p", &head, "-m", &message],
    )?;
    Ok(SnapshotCommit {
        commit,
        head,
        branch,
        tree_dirty: true,
        name: name.to_owned(),
        message,
        store,
    })
}

/// Write the bundle for `spec` into `out_dir` as `<name>-<short>.bundle`.
///
/// The shape follows [`BundleSpec::prerequisite`]. In the standalone shape the
/// snapshot's tree is re-committed *without a parent* first, because bundling
/// a parented commit with no prerequisite would drag the entire history in.
pub fn create_bundle(spec: &BundleSpec, out_dir: &Path) -> BundleResult<BundleFile> {
    if spec.prerequisite.as_deref() == Some(spec.commit.as_str()) {
        return Err(BundleError::NothingToTransfer {
            commit: spec.commit.clone(),
        });
    }
    if !spec.store.is_dir() {
        return Err(BundleError::StoreGone {
            path: spec.store.clone(),
        });
    }
    let env = store_env(&spec.store, &spec.root);
    let (shape, commit) = if let Some(prerequisite) = &spec.prerequisite {
        (BundleShape::Thin, reparent(spec, &env, prerequisite)?)
    } else {
        let tree = git_capture(
            &spec.root,
            &env,
            &["rev-parse", &format!("{}^{{tree}}", spec.commit)],
        )?;
        let orphan = git_capture(
            &spec.root,
            &env,
            &["commit-tree", &tree, "-m", &spec.message],
        )?;
        (BundleShape::Standalone, orphan)
    };
    git_capture(&spec.root, &env, &["update-ref", SNAPSHOT_REF, &commit])?;

    fs::create_dir_all(out_dir)
        .map_err(|error| BundleError::io("create the bundle directory", &error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(out_dir, fs::Permissions::from_mode(0o700));
    }
    let path = out_dir.join(format!("{}-{}.bundle", spec.name, short(&commit)));
    let _ = fs::remove_file(&path);
    let display = path.display().to_string();
    let mut args = vec!["bundle", "create", display.as_str()];
    let exclusion = spec
        .prerequisite
        .as_ref()
        .map(|prereq| format!("^{prereq}"));
    if let Some(exclusion) = exclusion.as_deref() {
        args.push(exclusion);
    }
    args.push(SNAPSHOT_REF);
    git_capture(&spec.root, &env, &args)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|error| BundleError::io("restrict the bundle to 0600", &error))?;
    }
    let bytes = fs::metadata(&path)
        .map_err(|error| BundleError::io("stat the bundle", &error))?
        .len();
    Ok(BundleFile {
        path,
        bytes,
        shape,
        commit,
        prerequisite: spec.prerequisite.clone(),
    })
}

/// Delete bundles older than `older_than`. Best effort, like every sweep in
/// this crate: a sweep failure must never fail a launch. Age alone decides,
/// unlike the secret-bundle sweep, because a bundle is inert once uploaded —
/// reaping a live one costs a rebuild, not a broken launch.
pub fn sweep_bundles(dir: &Path, older_than: Duration) -> usize {
    sweep(dir, older_than, |path| {
        path.extension().and_then(OsStr::to_str) == Some("bundle")
    })
}

/// Delete whole snapshot stores untouched for `older_than`.
///
/// Granularity is the store, never an object inside it: pruning objects would
/// eventually delete the commit a thin bundle names as its prerequisite, and
/// the failure would surface as a silent fallback to 46 MiB boots. A store is
/// touched on every snapshot of its worktree, so the threshold reads "this
/// worktree has not been launched in that long".
pub fn sweep_snapshot_stores(dir: &Path, older_than: Duration) -> usize {
    sweep(dir, older_than, Path::is_dir)
}

fn sweep(dir: &Path, older_than: Duration, selects: impl Fn(&Path) -> bool) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut swept = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !selects(&path) {
            continue;
        }
        let stale = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                SystemTime::now()
                    .duration_since(modified)
                    .is_ok_and(|age| age >= older_than)
            });
        if !stale {
            continue;
        }
        let removed = if path.is_dir() {
            fs::remove_dir_all(&path).is_ok()
        } else {
            fs::remove_file(&path).is_ok()
        };
        if removed {
            swept += 1;
        }
    }
    swept
}

/// The in-sandbox shell text that applies `bundle_remote` to `dest`.
///
/// Clone on a cold dest, fetch-and-reset on a warm one. Deliberately absent:
/// `git clean`. `.venv` and `node_modules` surviving a warm reboot is the
/// property that makes a long-lived per-worktree sandbox worth having — the
/// backend is healthy at +15 s warm against minutes cold.
///
/// **Ownership.** `process.exec` runs as root while the sandbox's interactive
/// user is `daytona` (uid 1000), so a checkout this script creates is unusable
/// from the web terminal. `git config --global --add safe.directory` — the
/// first suggested fix — writes `/root/.gitconfig` and does nothing for
/// `daytona`, so this does two things instead: `chown` to `daytona`, which
/// also lets that user *write*, and a `--system` `safe.directory` entry, which
/// keeps root's own later `git` calls working against the now daytona-owned
/// tree. Both are guarded on `id -u`, so the script runs unprivileged in tests
/// as a no-op.
pub fn apply_script(repo: &str, bundle_remote: &str, dest: &str) -> String {
    let repo = shell_quote(repo);
    let bundle = shell_quote(bundle_remote);
    let dest = shell_quote(dest);
    let owner = shell_quote(&format!("{SANDBOX_USER}:{SANDBOX_USER}"));
    format!(
        r#"set -eu
REPO={repo}
BUNDLE={bundle}
DEST={dest}
if [ "$(id -u)" = 0 ]; then
  git config --system --get-all safe.directory 2>/dev/null | grep -qxF "$DEST" \
    || git config --system --add safe.directory "$DEST"
fi
if [ -d "$DEST/.git" ]; then
  MODE=fetch
  if ! verify=$(git -C "$DEST" bundle verify "$BUNDLE" 2>&1 >/dev/null); then
    printf '%s\n' "$verify" >&2
    case "$verify" in
      *'{PREREQUISITE_MISSING}'*) exit {APPLY_PREREQUISITE_MISSING} ;;
      *) exit {APPLY_VERIFY_FAILED} ;;
    esac
  fi
  git -C "$DEST" fetch --no-tags "$BUNDLE" '{SNAPSHOT_REF}'
  git -C "$DEST" reset --hard FETCH_HEAD
else
  MODE=clone
  git clone --branch snap "$BUNDLE" "$DEST"
fi
if [ "$(id -u)" = 0 ]; then
  chown -R {owner} "$DEST" 2>/dev/null || true
fi
printf '{APPLY_HEAD_MARKER} %s %s %s\n' "$REPO" "$(git -C "$DEST" rev-parse HEAD)" "$MODE"
"#
    )
}

/// Guarantee the snapshot commit descends from the prerequisite.
///
/// Not a nicety; it cost a test to find. `git bundle create ^P R` derives its
/// prerequisite list from the *boundary* of `rev-list ^P R`. When `P` shares
/// no ancestry with `R` there is no boundary, so git records **no prerequisite
/// at all** and quietly writes a full-history bundle — larger than the
/// standalone shape, and passing `git bundle verify` in a repository that has
/// never seen `P`. Nothing fails; the 5 MiB warm re-boot silently becomes a
/// full-history one.
///
/// That is the normal case after a standalone boot, whose shape lands a
/// *parentless* commit in the sandbox. So when the prerequisite is not already
/// an ancestor, the same tree is re-committed onto it. The tree is unchanged,
/// so git still packs only what actually changed.
fn reparent(
    spec: &BundleSpec,
    env: &[(OsString, OsString)],
    prerequisite: &str,
) -> BundleResult<String> {
    let ancestry = git_output(
        &spec.root,
        env,
        &["merge-base", "--is-ancestor", prerequisite, &spec.commit],
    )?;
    if ancestry.status.success() {
        return Ok(spec.commit.clone());
    }
    let tree = git_capture(
        &spec.root,
        env,
        &["rev-parse", &format!("{}^{{tree}}", spec.commit)],
    )?;
    git_capture(
        &spec.root,
        env,
        &[
            "commit-tree",
            &tree,
            "-p",
            prerequisite,
            "-m",
            &spec.message,
        ],
    )
}

/// `git add -A` with the ignore list as exclude pathspecs.
///
/// The probe's first correction lives here twice over: the pathspec list is
/// filtered through `git check-ignore` so the command exits 0, and an exit 1
/// whose stderr is git's own ignored-paths advice is tolerated anyway, because
/// the index is written correctly before git returns. `--force` is never used:
/// it suppresses the error by staging every *other* gitignored path, which is
/// the exact class of leak the ignore list exists to prevent.
fn stage_worktree(root: &Path, env: &[(OsString, OsString)]) -> BundleResult<()> {
    let excludes = filter_excludes(root);
    let mut args: Vec<String> = vec![
        "add".to_owned(),
        "-A".to_owned(),
        "--".to_owned(),
        ".".to_owned(),
    ];
    args.extend(
        excludes
            .iter()
            .map(|pattern| format!(":(exclude){pattern}")),
    );
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = git_output(root, env, &borrowed)?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if output.status.code() == Some(1) && stderr.contains("ignored by one of your .gitignore files")
    {
        return Ok(());
    }
    Err(BundleError::Git {
        argv: format!("git {}", borrowed.join(" ")),
        status: output.status.code(),
        stderr,
    })
}

/// The ignore patterns not already covered by the repository's `.gitignore`.
///
/// Read from [`IGNORE_PATTERNS`] at call time rather than copied, so the list
/// has one home. Dropping an already-ignored pattern cannot widen what is
/// staged: `git add -A` skips gitignored untracked paths regardless. The one
/// nuance is a *tracked* file under a gitignored directory, whose modification
/// would be staged — but its content is in `HEAD`, so it is in the bundle
/// either way and nothing new leaves the host.
fn filter_excludes(root: &Path) -> Vec<&'static str> {
    let stdin = IGNORE_PATTERNS.join("\n");
    let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write as _;
            if let Some(pipe) = child.stdin.as_mut() {
                pipe.write_all(stdin.as_bytes())?;
            }
            drop(child.stdin.take());
            child.wait_with_output()
        })
    else {
        return IGNORE_PATTERNS.to_vec();
    };
    // Exit 0 means "some matched", 1 means "none matched"; anything else is an
    // error, and the safe reading of an error is to exclude everything and let
    // the advisory exit 1 above absorb the consequence.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return IGNORE_PATTERNS.to_vec();
    }
    let ignored: Vec<&str> = std::str::from_utf8(&output.stdout)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .collect();
    IGNORE_PATTERNS
        .iter()
        .copied()
        .filter(|pattern| !ignored.contains(pattern))
        .collect()
}

/// `GIT_DIR` / `GIT_WORK_TREE` / `GIT_INDEX_FILE` plus the commit identity.
/// The index lives in the store and is overwritten per snapshot; it is never
/// the user's, which is the whole point of `GIT_INDEX_FILE`.
fn store_env(git_dir: &Path, root: &Path) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = vec![
        ("GIT_DIR".into(), git_dir.as_os_str().to_owned()),
        ("GIT_WORK_TREE".into(), root.as_os_str().to_owned()),
        (
            "GIT_INDEX_FILE".into(),
            git_dir.join("repobox-index").into_os_string(),
        ),
    ];
    env.extend(
        SNAPSHOT_IDENTITY
            .iter()
            .map(|(name, value)| (OsString::from(*name), OsString::from(*value))),
    );
    env
}

fn snapshot_message(branch: &str, head: &str, dirty: bool) -> String {
    format!(
        "repobox snapshot of {branch}@{}, dirty={dirty}",
        short(head)
    )
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

fn git_output(
    root: &Path,
    env: &[(OsString, OsString)],
    args: &[&str],
) -> BundleResult<std::process::Output> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args(args);
    for (name, value) in env {
        command.env(name, value);
    }
    command
        .output()
        .map_err(|error| BundleError::io(format!("run `git {}`", args.join(" ")), &error))
}

/// Run git, refuse on any non-zero status, and return trimmed stdout.
fn git_capture(root: &Path, env: &[(OsString, OsString)], args: &[&str]) -> BundleResult<String> {
    let output = git_output(root, env, args)?;
    if !output.status.success() {
        return Err(BundleError::Git {
            argv: format!("git {}", args.join(" ")),
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Single-quote for `sh`. The inputs are host-controlled paths today, but they
/// reach a shell, and "host-controlled" is a property that erodes.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}
