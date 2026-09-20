//! The snapshot and its two bundle shapes, against a real git repository.
//!
//! Three assertions here are corrections the live probe run forced: the
//! ignored-path exit-1 wart, the stderr text that distinguishes a missing
//! prerequisite, and the fetch that cannot target a checked-out branch. A
//! fourth, the unrelated-ancestor re-commit, was found by these tests.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use repobox_runtime_hosted::bundle::{
    APPLY_HEAD_MARKER, APPLY_PREREQUISITE_MISSING, BundleShape, apply_script, create_bundle,
    snapshot_commit_in, sweep_bundles, sweep_snapshot_stores,
};
use tempfile::TempDir;

/// A worktree carrying one of every case the exclusion rules have to separate.
struct Fixture {
    home: TempDir,
    root: PathBuf,
    store: PathBuf,
    out: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = TempDir::new().expect("a scratch home");
        let root = home.path().join("repo");
        let store = home.path().join("store");
        let out = home.path().join("bundles");
        std::fs::create_dir_all(&root).expect("the worktree");
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@localhost"]);
        // `git commit` schedules `gc --auto`, and with `gc.autoDetach` (the
        // default) that runs in the BACKGROUND. It repacks this fixture's
        // loose objects into a pack while the test is still running, so the
        // "object store untouched" assertion below races it and sees the
        // count drop — which is what it did on the macOS runner, where the
        // timing differs enough to lose. The maintenance is git's, not this
        // module's, and a test that measures it is measuring the wrong thing.
        git(&root, &["config", "gc.auto", "0"]);
        git(&root, &["config", "maintenance.auto", "false"]);

        // `node_modules` is in BOTH .gitignore and IGNORE_PATTERNS, which is
        // exactly the overlap that makes `git add -A` exit 1.
        write(&root, ".gitignore", "node_modules/\n*.log\n");
        write(&root, "src/main.rs", "fn main() {}\n");
        write(&root, "docs/keep.md", "# keep\n");
        // Large and incompressible, so the thin shape has something
        // substantial to omit and the size comparison means something.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let noise: Vec<u8> = (0..200_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                u8::try_from((state >> 24) & 0xff).expect("one byte")
            })
            .collect();
        std::fs::create_dir_all(root.join("assets")).expect("the directory");
        std::fs::write(root.join("assets/blob.bin"), &noise).expect("the blob");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "initial"]);

        write(&root, "src/main.rs", "fn main() { dirty(); }\n");
        write(&root, "untracked.txt", "carried\n");
        write(&root, ".venv/pyvenv.cfg", "home = /usr\n");
        write(&root, "node_modules/pkg/index.js", "module.exports = 1;\n");
        write(&root, "sub/.pr-lens/report.json", "{}\n");
        write(&root, "thoughts/note.md", "private\n");

        Self {
            home,
            root,
            store,
            out,
        }
    }

    fn snapshot(&self) -> repobox_runtime_hosted::bundle::SnapshotCommit {
        snapshot_commit_in(&self.root, "fixture", &self.store).expect("a snapshot")
    }
}

fn bash(script: &str) -> std::process::Output {
    Command::new("bash")
        .arg("-c")
        .arg(script)
        .output()
        .expect("bash runs")
}

/// Clone a bundle and list every path in its head commit.
fn cloned_paths(bundle: &Path, into: &Path) -> Vec<String> {
    let output = Command::new("git")
        .args(["clone", "-q", "--branch", "snap"])
        .arg(bundle)
        .arg(into)
        .output()
        .expect("git clone runs");
    assert!(
        output.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(into, &["ls-tree", "-r", "--name-only", "HEAD"])
        .lines()
        .map(str::to_owned)
        .collect()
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
    // The object store is listed rather than counted. A count that differs
    // says only "something changed" and leaves the next reader — on a runner
    // they cannot log into — to guess; the paths name the file, which is the
    // difference between diagnosing this in one CI round and in five.
    let objects = object_inventory(&root.join(".git/objects"));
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

/// Every file under `.git/objects`, as sorted paths relative to it.
fn object_inventory(dir: &Path) -> String {
    let mut found = Vec::new();
    collect_files(dir, dir, &mut found);
    found.sort_unstable();
    format!("{} objects [{}]", found.len(), found.join(" "))
}

fn collect_files(dir: &Path, base: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, base, found);
        } else if let Ok(relative) = path.strip_prefix(base) {
            found.push(relative.to_string_lossy().into_owned());
        }
    }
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
        "status, HEAD, reflog, refs and the object store must all be untouched"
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

#[test]
fn a_standalone_bundle_clones_into_a_sandbox_with_no_history() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let bundle = create_bundle(&snapshot.spec(&fixture.root, None), &fixture.out)
        .expect("a standalone bundle");
    assert_eq!(bundle.shape, BundleShape::Standalone);

    let clone = fixture.home.path().join("clone");
    let paths = cloned_paths(&bundle.path, &clone);
    assert!(paths.iter().any(|path| path == "untracked.txt"));
    assert!(!paths.iter().any(|path| path == "thoughts/note.md"));
    assert_eq!(
        std::fs::read_to_string(clone.join("src/main.rs")).expect("the cloned file"),
        "fn main() { dirty(); }\n"
    );
    assert_eq!(
        git(&clone, &["rev-parse", "HEAD"]),
        bundle.commit,
        "the standalone shape lands its own parentless commit, not the upstream sha"
    );
    assert_eq!(
        git(&clone, &["rev-list", "--count", "HEAD"]),
        "1",
        "a standalone bundle carries no history"
    );
}

#[test]
fn a_thin_bundle_omits_what_the_sandbox_already_has() {
    let fixture = Fixture::new();
    let first = fixture.snapshot();
    let standalone =
        create_bundle(&first.spec(&fixture.root, None), &fixture.out).expect("a standalone bundle");
    let clone = fixture.home.path().join("clone");
    cloned_paths(&standalone.path, &clone);

    write(&fixture.root, "src/main.rs", "fn main() { dirtier(); }\n");
    let second = fixture.snapshot();
    let thin = create_bundle(
        &second.spec(&fixture.root, Some(standalone.commit.clone())),
        &fixture.out,
    )
    .expect("a thin bundle");
    assert_eq!(thin.shape, BundleShape::Thin);
    // The property `reparent` exists to keep: without the re-commit onto the
    // prerequisite, git records no prerequisite and writes full history, which
    // is larger than the standalone shape rather than a fraction of it.
    assert!(
        thin.bytes * 10 < standalone.bytes,
        "a thin bundle must omit the unchanged blobs: {} vs {}",
        thin.bytes,
        standalone.bytes
    );

    let verify = Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["bundle", "verify"])
        .arg(&thin.path)
        .output()
        .expect("git runs");
    assert!(
        verify.status.success(),
        "the prerequisite is present, so verify must pass: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn a_missing_prerequisite_fails_verify_with_the_text_the_script_matches() {
    let fixture = Fixture::new();
    let first = fixture.snapshot();
    let standalone =
        create_bundle(&first.spec(&fixture.root, None), &fixture.out).expect("a standalone bundle");
    write(&fixture.root, "src/main.rs", "fn main() { dirtier(); }\n");
    let thin = create_bundle(
        &fixture
            .snapshot()
            .spec(&fixture.root, Some(standalone.commit)),
        &fixture.out,
    )
    .expect("a thin bundle");

    let bare = fixture.home.path().join("bare");
    std::fs::create_dir_all(&bare).expect("the directory");
    git(&bare, &["init", "-q", "-b", "main"]);
    let verify = Command::new("git")
        .arg("-C")
        .arg(&bare)
        .args(["bundle", "verify"])
        .arg(&thin.path)
        .output()
        .expect("git runs");
    assert_eq!(
        verify.status.code(),
        Some(1),
        "git exits 1, not 64 — the sentinel is the script's own"
    );
    assert!(
        String::from_utf8_lossy(&verify.stderr)
            .contains("Repository lacks these prerequisite commits"),
        "the script matches this text, so it must be what git prints"
    );
}

#[test]
fn the_apply_script_clones_then_fetches_and_never_cleans() {
    let fixture = Fixture::new();
    let first = fixture.snapshot();
    let standalone =
        create_bundle(&first.spec(&fixture.root, None), &fixture.out).expect("a standalone bundle");
    let dest = fixture.home.path().join("sandbox/fixture");

    let cold = bash(&apply_script(
        "fixture",
        &standalone.path.to_string_lossy(),
        &dest.to_string_lossy(),
    ));
    assert!(
        cold.status.success(),
        "cold apply failed: {}",
        String::from_utf8_lossy(&cold.stderr)
    );
    assert!(
        String::from_utf8_lossy(&cold.stdout).contains(&format!(
            "{APPLY_HEAD_MARKER} fixture {}",
            standalone.commit
        )),
        "the marker line must name the landed commit"
    );

    // The property the whole long-lived-sandbox design rests on.
    write(&dest, ".venv/marker", "survives\n");

    write(&fixture.root, "src/main.rs", "fn main() { warmer(); }\n");
    let thin = create_bundle(
        &fixture
            .snapshot()
            .spec(&fixture.root, Some(standalone.commit)),
        &fixture.out,
    )
    .expect("a thin bundle");

    let warm = bash(&apply_script(
        "fixture",
        &thin.path.to_string_lossy(),
        &dest.to_string_lossy(),
    ));
    assert!(
        warm.status.success(),
        "warm apply failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    assert_eq!(
        git(&dest, &["rev-parse", "HEAD"]),
        thin.commit,
        "the warm apply must land on the new snapshot commit"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join(".venv/marker")).expect("the marker"),
        "survives\n",
        "there is no `git clean` in the script, and there must never be one"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("src/main.rs")).expect("the file"),
        "fn main() { warmer(); }\n"
    );
}

#[test]
fn the_apply_script_exits_64_when_the_prerequisite_is_missing() {
    let fixture = Fixture::new();
    let standalone = create_bundle(&fixture.snapshot().spec(&fixture.root, None), &fixture.out)
        .expect("a standalone bundle");
    write(&fixture.root, "src/main.rs", "fn main() { dirtier(); }\n");
    let thin = create_bundle(
        &fixture
            .snapshot()
            .spec(&fixture.root, Some(standalone.commit)),
        &fixture.out,
    )
    .expect("a thin bundle");

    // A dest that exists, so the script takes the warm path, and that has
    // never seen the prerequisite.
    let dest = fixture.home.path().join("stale");
    std::fs::create_dir_all(&dest).expect("the directory");
    git(&dest, &["init", "-q", "-b", "main"]);

    let applied = bash(&apply_script(
        "fixture",
        &thin.path.to_string_lossy(),
        &dest.to_string_lossy(),
    ));
    assert_eq!(
        applied.status.code(),
        Some(APPLY_PREREQUISITE_MISSING),
        "the host's only recovery signal: {}",
        String::from_utf8_lossy(&applied.stderr)
    );
}

#[test]
fn a_prerequisite_equal_to_the_snapshot_refuses_rather_than_building_an_empty_bundle() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let spec = snapshot.spec(&fixture.root, Some(snapshot.commit.clone()));
    let error = create_bundle(&spec, &fixture.out).expect_err("nothing to transfer");
    assert_eq!(error.code(), "hosted_bundle_failed");
    assert!(error.to_string().contains("already at"));
}

#[test]
fn the_sweep_removes_bundles_past_the_threshold_and_nothing_else() {
    let fixture = Fixture::new();
    let bundle = create_bundle(&fixture.snapshot().spec(&fixture.root, None), &fixture.out)
        .expect("a bundle");
    std::fs::write(fixture.out.join("notes.txt"), "not a bundle").expect("a decoy");

    assert_eq!(sweep_bundles(&fixture.out, Duration::from_hours(1)), 0);
    assert!(bundle.path.exists());
    assert_eq!(sweep_bundles(&fixture.out, Duration::ZERO), 1);
    assert!(!bundle.path.exists());
    assert!(
        fixture.out.join("notes.txt").exists(),
        "only *.bundle is swept"
    );
}

/// Sizes for the fixture, printed rather than asserted: the absolute numbers
/// are a property of this tiny tree, but the ratio is the design's premise.
///
/// Measured here: standalone 200 723 B (the 200 KiB blob dominates), thin
/// 499 B — the ratio the design rests on, in miniature. Against the real
/// neura-harness: standalone 1 231 504 B, thin 2 215 B.
#[test]
fn measured_fixture_bundle_sizes() {
    let fixture = Fixture::new();
    let standalone = create_bundle(&fixture.snapshot().spec(&fixture.root, None), &fixture.out)
        .expect("a standalone bundle");
    write(&fixture.root, "src/main.rs", "fn main() { again(); }\n");
    let thin = create_bundle(
        &fixture
            .snapshot()
            .spec(&fixture.root, Some(standalone.commit)),
        &fixture.out,
    )
    .expect("a thin bundle");
    println!(
        "fixture bundle sizes: standalone {} B, thin {} B",
        standalone.bytes, thin.bytes
    );
    assert!(standalone.bytes > 0 && thin.bytes > 0);
}
