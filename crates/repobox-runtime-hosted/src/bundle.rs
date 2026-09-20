//! Host-side capture of a dirty worktree as a git commit.
//!
//! A hosted sandbox needs the developer's *uncommitted* tree, and it needs it
//! as a real repository: `git rev-parse HEAD` has to answer, the frontend
//! release stamper reads it, and an agent inside the sandbox expects
//! `git diff` to mean something. A tarball gives none of that and needs a
//! hand-rolled deletion manifest to re-sync; a git bundle gives all of it, and
//! re-sync is `git fetch`.
//!
//! A bundle carries only *committed* content, so this module manufactures a
//! commit for the dirty tree — without touching the user's repository at all.
//! A side `GIT_DIR` whose `objects/info/alternates` points back at the real
//! object store, a side `GIT_INDEX_FILE`, and `commit-tree`, which writes no
//! reflog and moves no ref. The user's index, `HEAD`, refs, reflog and object
//! count are byte-identical afterwards; the tests assert it.
//!
//! One correction from the live probe run (`11-risk-probes.md`, experiment 2)
//! is load-bearing here and documented where it is applied: the `git add -A`
//! exit-1 wart, in [`filter_excludes`]. The bundles themselves, and the
//! in-sandbox script that applies them, build on this module.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use repobox_core::paths::RepoboxPaths;
use repobox_core::{ErrorKind, RepoboxError};

use crate::ignore::IGNORE_PATTERNS;

/// The error code every bundle refusal carries.
///
/// Not a [`repobox_core::stack_errors::StackErrorCode`] variant yet: nothing
/// user-facing raises it until the sync is wired into `stack up`, and the
/// catalog is frozen public surface. `RepoboxError::new` takes the code as a
/// string, so the wire shape is already final.
pub const BUNDLE_ERROR_CODE: &str = "hosted_bundle_failed";

/// The single ref every bundle carries. Named, because `git bundle create`
/// refuses a raw sha with `fatal: Refusing to create empty bundle.`
pub const SNAPSHOT_REF: &str = "refs/heads/snap";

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
        }
    }
}

impl std::error::Error for BundleError {}

impl From<BundleError> for RepoboxError {
    fn from(error: BundleError) -> Self {
        Self::new(ErrorKind::Runtime, error.code(), error.to_string()).with_suggestion(
            "Run `git status` in the worktree the message names to confirm it is a readable git repository, then retry `repobox stack up`.",
        )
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
/// excluded paths. That case is worth distinguishing because it keeps the
/// sandbox's sha equal to the real one.
#[derive(Debug)]
pub struct SnapshotCommit {
    /// The commit to bundle.
    pub commit: String,
    /// The worktree's real `HEAD`, which is what `SANDBOX_GIT_SHA` should
    /// carry. It is not always `commit`.
    pub head: String,
    /// `HEAD`'s branch, or `HEAD` when detached. Message material only.
    pub branch: String,
    /// Whether a commit had to be synthesised.
    pub tree_dirty: bool,
    /// The repository's short name, as passed to [`snapshot_commit`].
    pub name: String,
    /// The snapshot commit's message.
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
}

/// Where the durable snapshot stores live. Under the cache dir rather than the
/// state dir: losing one costs a larger transfer later, never correctness.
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
