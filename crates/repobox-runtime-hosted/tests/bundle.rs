//! The snapshot half: a commit for the dirty tree, taken without touching it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use repobox_runtime_hosted::bundle::{snapshot_commit_in, sweep_snapshot_stores};
use tempfile::TempDir;

/// A worktree carrying one of every case the exclusion rules have to separate.
struct Fixture {
    home: TempDir,
    root: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = TempDir::new().expect("a scratch home");
        let root = home.path().join("repo");
        let store = home.path().join("store");
        std::fs::create_dir_all(&root).expect("the worktree");
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@localhost"]);

        // `node_modules` is in BOTH .gitignore and IGNORE_PATTERNS, which is
        // exactly the overlap that makes `git add -A` exit 1.
        write(&root, ".gitignore", "node_modules/\n*.log\n");
        write(&root, "src/main.rs", "fn main() {}\n");
        write(&root, "docs/keep.md", "# keep\n");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "initial"]);

        write(&root, "src/main.rs", "fn main() { dirty(); }\n");
        write(&root, "untracked.txt", "carried\n");
        write(&root, ".venv/pyvenv.cfg", "home = /usr\n");
        write(&root, "node_modules/pkg/index.js", "module.exports = 1;\n");
        write(&root, "sub/.pr-lens/report.json", "{}\n");
        write(&root, "thoughts/note.md", "private\n");

        Self { home, root, store }
    }

    fn snapshot(&self) -> repobox_runtime_hosted::bundle::SnapshotCommit {
        snapshot_commit_in(&self.root, "fixture", &self.store).expect("a snapshot")
    }
}

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("the directory");
    std::fs::write(path, contents).expect("the file");
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Read the snapshot commit through the store, which is the only place it is
/// resolvable.
fn snapshot_paths(store: &Path, commit: &str) -> Vec<String> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(store)
        .args(["ls-tree", "-r", "--name-only", commit])
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "ls-tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The invariants the probe run captured, minus the index mtime, which needs
/// to be read without an intervening git call.
fn repository_fingerprint(root: &Path) -> String {
    let objects = walk_count(&root.join(".git/objects"));
    format!(
        "{}|{}|{}|{}|{objects}",
        git(root, &["status", "--porcelain"]),
        git(root, &["rev-parse", "HEAD"]),
        git(root, &["reflog", "--format=%H %gs"]),
        git(root, &["show-ref"]),
    )
}

/// Read the index's mtime without running git, which would refresh it.
fn index_mtime(root: &Path) -> std::time::SystemTime {
    std::fs::metadata(root.join(".git/index"))
        .and_then(|metadata| metadata.modified())
        .expect("the index")
}

fn walk_count(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            if entry.path().is_dir() {
                walk_count(&entry.path())
            } else {
                1
            }
        })
        .sum()
}

#[test]
fn the_snapshot_carries_the_dirty_tree_and_leaves_the_ignored_directories_behind() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    assert!(snapshot.tree_dirty, "the fixture worktree is dirty");
    assert_ne!(snapshot.commit, snapshot.head);

    let paths = snapshot_paths(snapshot.store(), &snapshot.commit);
    for carried in ["src/main.rs", "docs/keep.md", "untracked.txt", ".gitignore"] {
        assert!(
            paths.iter().any(|path| path == carried),
            "{carried} missing from {paths:?}"
        );
    }
    for excluded in [
        ".venv/pyvenv.cfg",
        "node_modules/pkg/index.js",
        "sub/.pr-lens/report.json",
        "thoughts/note.md",
    ] {
        assert!(
            !paths.iter().any(|path| path == excluded),
            "{excluded} leaked into the snapshot"
        );
    }

    let blob = Command::new("git")
        .arg("--git-dir")
        .arg(snapshot.store())
        .args(["show", &format!("{}:src/main.rs", snapshot.commit)])
        .output()
        .expect("git runs");
    assert_eq!(
        String::from_utf8_lossy(&blob.stdout),
        "fn main() { dirty(); }\n",
        "the snapshot must carry the uncommitted edit, not HEAD's version"
    );
}

#[test]
fn the_source_repository_is_byte_identical_afterwards() {
    let fixture = Fixture::new();
    let before = repository_fingerprint(&fixture.root);
    // Read directly, and with no git invocation between the two readings:
    // `git status` rewrites the index itself whenever an entry is racily clean
    // (written in the same second the index was), so a fingerprint that spans
    // a status call measures git's own housekeeping rather than this module's.
    let index_before = index_mtime(&fixture.root);
    fixture.snapshot();
    assert_eq!(
        index_before,
        index_mtime(&fixture.root),
        "GIT_INDEX_FILE must keep `git add -A` out of the user's index"
    );
    assert_eq!(
        before,
        repository_fingerprint(&fixture.root),
        "status, HEAD, reflog, refs and object count must all be untouched"
    );
}

#[test]
fn a_clean_tree_reuses_head_instead_of_synthesising_a_commit() {
    let fixture = Fixture::new();
    git(&fixture.root, &["checkout", "--", "src/main.rs"]);
    for path in ["untracked.txt", ".venv", "sub", "thoughts"] {
        let target = fixture.root.join(path);
        if target.is_dir() {
            std::fs::remove_dir_all(target).expect("remove");
        } else {
            std::fs::remove_file(target).expect("remove");
        }
    }
    let snapshot = fixture.snapshot();
    assert!(!snapshot.tree_dirty);
    assert_eq!(snapshot.commit, snapshot.head);
    assert_eq!(snapshot.branch, "main");
}

#[test]
fn an_excluded_only_dirty_tree_still_counts_as_clean() {
    let fixture = Fixture::new();
    git(&fixture.root, &["checkout", "--", "src/main.rs"]);
    std::fs::remove_file(fixture.root.join("untracked.txt")).expect("remove");
    // `.venv`, `node_modules`, `sub/.pr-lens` and `thoughts` all remain.
    let snapshot = fixture.snapshot();
    assert_eq!(
        snapshot.commit, snapshot.head,
        "dirt confined to excluded paths must not cost a synthesised commit"
    );
}

#[test]
fn re_snapshotting_an_unchanged_worktree_yields_the_identical_commit() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.snapshot().commit,
        fixture.snapshot().commit,
        "pinned commit dates make the snapshot a pure function of its content, \
         which is what lets a re-boot detect that there is nothing to transfer"
    );
}

#[test]
fn one_store_serves_one_worktree_and_the_sweep_takes_it_whole() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let store = snapshot.store().to_path_buf();
    assert!(store.starts_with(&fixture.store), "{store:?}");
    assert_eq!(
        std::fs::read_dir(&fixture.store).expect("the base").count(),
        1,
        "the store is keyed by the worktree, so one worktree means one store"
    );
    drop(snapshot);

    assert_eq!(
        sweep_snapshot_stores(&fixture.store, Duration::from_hours(1)),
        0
    );
    assert!(
        store.is_dir(),
        "a store must outlive the launch that wrote it"
    );
    assert_eq!(sweep_snapshot_stores(&fixture.store, Duration::ZERO), 1);
    assert!(!store.exists());
    assert!(fixture.home.path().exists());
}
