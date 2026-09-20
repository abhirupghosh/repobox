#![cfg(unix)]

//! The three paths a worktree sync has, driven end to end against real git
//! repositories and a recording transport.
//!
//! They are the whole design: a first boot sends standalone bundles because
//! the record names no prerequisite, a resume sends thin ones because it does,
//! and a sandbox that refuses a thin one gets a standalone rebuild and exactly
//! one retry. None of the three is observable from a unit test of any single
//! function — what makes them right is which bundle shape reaches which verb —
//! so they are tested here, at the seam, with git doing real work.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use repobox_core::Result;
use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_daytona::sync::{
    self, CHECKOUT_DEST, CHECKOUT_NAME, FRONTEND_DEST, FRONTEND_NAME, HARNESS_DEST, HARNESS_NAME,
    SyncRequest, SyncTransport,
};
use repobox_runtime_hosted::roots::{FrontendRootSource, HostedRoots};
use serde_json::{Value, json};

/// One `(verb, request)` the sync made.
type Call = (String, Value);

/// A transport that records every call and answers from a queue.
///
/// The queue is per *apply*, and holds the exit code the sandbox reports. `0`
/// succeeds with a head derived from the bundle the host actually sent, which
/// is what makes "the record stores what the sandbox reported" a real
/// assertion rather than an echo of the host's own expectation.
struct FakeSandbox {
    calls: Mutex<Vec<Call>>,
    apply_exits: Mutex<Vec<i32>>,
}

impl FakeSandbox {
    fn new(apply_exits: &[i32]) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            apply_exits: Mutex::new(apply_exits.to_vec()),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn verbs(&self) -> Vec<String> {
        self.calls().into_iter().map(|(verb, _)| verb).collect()
    }

    /// Every `bundle_push` of a git bundle, as `(remote path, bytes on disk)`.
    fn bundle_pushes(&self) -> Vec<(String, u64)> {
        self.calls()
            .into_iter()
            .filter(|(verb, request)| {
                verb == "bundle_push"
                    && request["remote_path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with(".bundle"))
            })
            .map(|(_, request)| {
                let local = PathBuf::from(request["local_path"].as_str().unwrap());
                (
                    request["remote_path"].as_str().unwrap().to_owned(),
                    std::fs::metadata(&local).map_or(0, |meta| meta.len()),
                )
            })
            .collect()
    }

    /// The host file most recently pushed to `remote`.
    ///
    /// The apply request carries only the sandbox-side path, and the two
    /// differ: a bundle's file name on the host carries the commit it holds,
    /// which is what keeps two shapes of the same repository from colliding.
    fn local_for(&self, remote: &str) -> PathBuf {
        self.calls()
            .into_iter()
            .rev()
            .find(|(verb, request)| verb == "bundle_push" && request["remote_path"] == remote)
            .map(|(_, request)| PathBuf::from(request["local_path"].as_str().unwrap()))
            .expect("every apply follows the push of its own bundle")
    }

    fn applies(&self) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|(verb, _)| verb == "bundle_apply")
            .map(|(_, request)| request)
            .collect()
    }
}

#[async_trait::async_trait]
impl SyncTransport for FakeSandbox {
    async fn invoke(&self, verb: &str, request: &Value) -> Result<Value> {
        self.calls
            .lock()
            .unwrap()
            .push((verb.to_owned(), request.clone()));
        if verb != "bundle_apply" {
            return Ok(json!({"data": {"bytes": 0}}));
        }
        let entry = &request["repos"][0];
        let exit = {
            let mut queue = self.apply_exits.lock().unwrap();
            if queue.is_empty() { 0 } else { queue.remove(0) }
        };
        // The head the sandbox reports is read out of the bundle the host
        // really wrote, so a test asserting the record matches it is asserting
        // the round trip and not the host's own guess.
        let head = bundle_tip(&self.local_for(entry["bundle"].as_str().unwrap()));
        Ok(json!({"data": {"applied": [{
            "name": entry["name"],
            "bundle": entry["bundle"],
            "dest": entry["dest"],
            "exit_code": exit,
            "head": if exit == 0 { Value::String(head) } else { Value::Null },
            "mode": if exit == 0 { json!("clone") } else { Value::Null },
            "output": if exit == 0 { "" } else { "fatal: Repository lacks these prerequisite commits" },
        }]}}))
    }
}

/// The tip a bundle carries, read with git rather than assumed.
///
/// The fake never sees the host's `BundleFile`, so the sha it reports has to
/// come from the bundle itself — which is what makes the round trip a real
/// assertion instead of an echo of the host's own expectation.
/// The commits a bundle declares it needs the receiver to already have.
///
/// Read out of the bundle header, where each prerequisite is a line beginning
/// `-<sha>`. Not through `git bundle verify`: that needs a repository holding
/// the prerequisite, and the whole point of a prerequisite here is that it
/// lives in the snapshot store and in the sandbox, not in the worktree.
///
/// Their presence is what makes a bundle thin. A "thin" bundle that named none
/// would silently be a full-history one -- the exact failure mode
/// `bundle.rs::reparent` exists to prevent, and one that passes `verify` in a
/// repository that has never seen the prerequisite.
fn bundle_prerequisites(path: &Path) -> Vec<String> {
    let bytes = std::fs::read(path).expect("read the bundle");
    String::from_utf8_lossy(&bytes[..bytes.len().min(8192)])
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix('-'))
        .map(|rest| {
            rest.split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .filter(|sha| sha.len() == 40)
        .collect()
}

fn bundle_tip(path: &Path) -> String {
    let output = Command::new("git")
        .args(["bundle", "list-heads"])
        .arg(path)
        .output()
        .expect("read the bundle's heads");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned()
}

struct Workspace {
    home: tempfile::TempDir,
    paths: RepoboxPaths,
}

impl Workspace {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("a scratch home");
        let paths = RepoboxPaths {
            config_dir: home.path().join("config"),
            state_dir: home.path().join("state"),
            cache_dir: home.path().join("cache"),
        };
        Self { home, paths }
    }

    /// A git repository with one commit, and a dirty working tree if asked.
    fn repo(&self, name: &str) -> PathBuf {
        let root = self.home.path().join(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "t@example.invalid"]);
        git(&root, &["config", "user.name", "test"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "one"]);
        root
    }

    fn roots(&self, harness: bool) -> HostedRoots {
        HostedRoots {
            checkout: self.repo("platform"),
            frontend: self.repo("neura-frontend"),
            frontend_source: FrontendRootSource::Sibling,
            harness: harness.then(|| self.repo("neura-harness")),
        }
    }
}

fn head_of(root: &Path) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("read HEAD");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Run a sync, returning the report and every event it emitted.
fn run(
    workspace: &Workspace,
    roots: &HostedRoots,
    synced: &BTreeMap<String, String>,
    dry_run: bool,
    sandbox: &FakeSandbox,
) -> (sync::SyncReport, Vec<(String, Value)>) {
    let mut events: Vec<(String, Value)> = Vec::new();
    let report = {
        let mut sink = |event: &str, value: Value| {
            events.push((event.to_owned(), value));
            Ok(())
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(sync::sync_worktrees(
                SyncRequest {
                    sandbox_id: "sb-1",
                    roots,
                    paths: &workspace.paths,
                    synced_commits: synced,
                    dry_run,
                },
                sandbox,
                &mut sink,
            ))
            .expect("the sync")
    };
    (report, events)
}

fn events_named<'a>(events: &'a [(String, Value)], name: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|(event, _)| event == name)
        .map(|(_, value)| value)
        .collect()
}

/// A sandbox that was just created holds nothing, so the record names no
/// prerequisite and every root goes standalone. Sending a thin bundle here
/// would be refused by `git bundle verify` inside the sandbox — the recovery
/// would work, but the launch would have paid for two uploads to learn a fact
/// the record already stated.
#[test]
fn a_first_boot_sends_a_standalone_bundle_for_every_root() {
    let workspace = Workspace::new();
    let roots = workspace.roots(false);
    let sandbox = FakeSandbox::new(&[]);

    let (report, events) = run(&workspace, &roots, &BTreeMap::new(), false, &sandbox);

    let plans = events_named(&events, "hosted_sync_plan");
    assert_eq!(plans.len(), 2);
    for plan in &plans {
        assert_eq!(plan["shape"], "standalone");
        assert_eq!(plan["prerequisite"], Value::Null);
    }
    assert_eq!(report.applied.len(), 2);
    assert_eq!(
        report
            .applied
            .iter()
            .map(|repo| repo.name.as_str())
            .collect::<Vec<_>>(),
        [CHECKOUT_NAME, FRONTEND_NAME],
        "the backend goes first; it is the one the supervisor waits on"
    );
    assert!(report.applied.iter().all(|repo| !repo.retried_standalone));

    // Each root is one push then one apply, in that order.
    assert_eq!(
        sandbox.verbs(),
        ["bundle_push", "bundle_apply", "bundle_push", "bundle_apply"]
    );
    let applies = sandbox.applies();
    assert_eq!(applies[0]["repos"][0]["dest"], CHECKOUT_DEST);
    assert_eq!(applies[1]["repos"][0]["dest"], FRONTEND_DEST);
    assert!(
        applies[0]["repos"][0]["script"]
            .as_str()
            .unwrap()
            .contains("git clone --branch snap"),
        "the shell the sandbox runs is rendered host-side and carried"
    );
    assert_eq!(
        applies[0]["marker"], "repobox-bundle-head",
        "the marker travels with the script so the two cannot drift"
    );

    // The record stores the commit the SANDBOX reported.
    for repo in &report.applied {
        assert_eq!(
            report.synced_commits.get(&repo.name),
            Some(&repo.head),
            "the next boot's prerequisite is the observed head"
        );
    }
}

/// A resume names a prerequisite, so the bundle is thin — and dramatically
/// smaller, which is the entire reason a long-lived sandbox is worth keeping.
#[test]
fn a_resume_with_synced_commits_sends_a_thin_bundle() {
    let workspace = Workspace::new();
    let roots = workspace.roots(false);

    let cold = FakeSandbox::new(&[]);
    let (first, _) = run(&workspace, &roots, &BTreeMap::new(), false, &cold);

    // An edit, and an untracked file the developer has not committed: the
    // whole point of snapshotting a dirty tree.
    std::fs::write(
        roots.checkout.join("src/main.rs"),
        "fn main() { warm(); }\n",
    )
    .unwrap();
    std::fs::write(roots.checkout.join("scratch.txt"), "uncommitted\n").unwrap();

    let warm = FakeSandbox::new(&[]);
    let (second, events) = run(&workspace, &roots, &first.synced_commits, false, &warm);

    let plans = events_named(&events, "hosted_sync_plan");
    assert_eq!(plans[0]["shape"], "thin");
    assert_eq!(
        plans[0]["prerequisite"],
        Value::String(first.synced_commits[CHECKOUT_NAME].clone()),
        "the prerequisite is read off the record and never guessed"
    );
    assert_eq!(
        plans[0]["dirty"], true,
        "the uncommitted tree was snapshotted"
    );

    assert_eq!(
        plans[0]["fallback"],
        Value::Null,
        "the prerequisite was usable"
    );
    // The bundle really is thin: it names its prerequisite, which is the
    // property a repository that has never seen that commit refuses on. Sizes
    // are not asserted here -- on a two-file fixture the packfile header
    // dominates, and `bundle.rs` pins the tenth-size ratio on a real tree.
    let sent = warm.bundle_pushes()[0].0.clone();
    let prerequisites = bundle_prerequisites(&warm.local_for(&sent));
    assert_eq!(
        prerequisites,
        vec![first.synced_commits[CHECKOUT_NAME].clone()]
    );

    assert_ne!(
        second.synced_commits[CHECKOUT_NAME], first.synced_commits[CHECKOUT_NAME],
        "the sandbox moved, so the next prerequisite moved with it"
    );
}

/// The whole error story. The sandbox refuses the thin bundle, and the host
/// rebuilds the same snapshot standalone and applies it once — no state to
/// reconcile, and no second fallback to design.
#[test]
fn a_refused_prerequisite_rebuilds_standalone_and_retries_exactly_once() {
    let workspace = Workspace::new();
    let roots = workspace.roots(false);

    // A real first boot, so the record names a prerequisite the HOST can
    // resolve. Only then is the refusal the sandbox's, which is the path under
    // test; an unresolvable one is a different fallback with a different name.
    let cold = FakeSandbox::new(&[]);
    let (first, _) = run(&workspace, &roots, &BTreeMap::new(), false, &cold);
    std::fs::write(
        roots.checkout.join("src/main.rs"),
        "fn main() { edited(); }\n",
    )
    .unwrap();
    std::fs::write(
        roots.frontend.join("src/main.rs"),
        "fn main() { edited(); }\n",
    )
    .unwrap();

    // Exit 64 on the backend's first apply, then success for everything else.
    let sandbox = FakeSandbox::new(&[64]);
    let (report, events) = run(&workspace, &roots, &first.synced_commits, false, &sandbox);

    let plans = events_named(&events, "hosted_sync_plan");
    assert_eq!(
        plans.len(),
        3,
        "the rebuilt bundle is planned again, so the second upload is reported too"
    );
    assert_eq!(plans[0]["shape"], "thin");
    assert_eq!(plans[0]["fallback"], Value::Null);
    assert_eq!(plans[1]["shape"], "standalone");
    assert_eq!(plans[1]["prerequisite"], Value::Null);
    assert_eq!(
        plans[1]["fallback"], "prerequisite_missing",
        "the event says why a standalone bundle followed a thin one"
    );

    let backend = &report.applied[0];
    assert!(backend.retried_standalone);
    assert_eq!(
        sync::shape_token(backend.shape),
        "standalone",
        "the shape reported is the one that actually landed"
    );
    assert!(!report.applied[1].retried_standalone);
    let applied = events_named(&events, "hosted_sync_applied");
    assert_eq!(applied[0]["retried_standalone"], true);
    assert_eq!(applied[1]["retried_standalone"], false);

    // Exactly one retry: three applies for two roots, never four.
    assert_eq!(sandbox.applies().len(), 3);
    assert_eq!(
        sandbox.verbs(),
        [
            "bundle_push",
            "bundle_apply",
            "bundle_push",
            "bundle_apply",
            "bundle_push",
            "bundle_apply"
        ]
    );
}

/// A prerequisite the *host* cannot resolve is a different failure with a
/// different remedy: the snapshot store holding it was swept, or the record
/// came from another machine. `sweep_snapshot_stores` promises that losing a
/// store costs a larger bundle and never correctness, so the sync builds
/// standalone rather than failing the launch — and says so, before any upload.
#[test]
fn an_unresolvable_prerequisite_falls_back_standalone_without_an_upload() {
    let workspace = Workspace::new();
    let roots = workspace.roots(false);
    let mut swept = BTreeMap::new();
    swept.insert(CHECKOUT_NAME.to_owned(), "0".repeat(40));
    swept.insert(FRONTEND_NAME.to_owned(), "0".repeat(40));

    let sandbox = FakeSandbox::new(&[]);
    let (report, events) = run(&workspace, &roots, &swept, false, &sandbox);

    let plans = events_named(&events, "hosted_sync_plan");
    assert_eq!(plans.len(), 2, "the fallback is decided before any upload");
    for plan in &plans {
        assert_eq!(plan["shape"], "standalone");
        assert_eq!(plan["fallback"], "prerequisite_unresolvable");
    }
    assert_eq!(report.applied.len(), 2);
    assert!(
        report.applied.iter().all(|repo| !repo.retried_standalone),
        "nothing was retried; the host never sent the thin bundle at all"
    );
    assert_eq!(sandbox.applies().len(), 2);
}

/// A standalone apply that fails too is a real failure. A standalone bundle
/// needs nothing to already be there, so there is nothing left to fall back
/// to, and reporting success would let the record claim a commit the sandbox
/// does not hold.
#[test]
fn a_standalone_retry_that_also_fails_is_raised() {
    let workspace = Workspace::new();
    let roots = workspace.roots(false);
    let cold = FakeSandbox::new(&[]);
    let (first, _) = run(&workspace, &roots, &BTreeMap::new(), false, &cold);
    std::fs::write(
        roots.checkout.join("src/main.rs"),
        "fn main() { edited(); }\n",
    )
    .unwrap();
    let stale = first.synced_commits.clone();

    let sandbox = FakeSandbox::new(&[64, 64]);
    let mut sink = |_: &str, _: Value| Ok(());
    let error = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(sync::sync_worktrees(
            SyncRequest {
                sandbox_id: "sb-1",
                roots: &roots,
                paths: &workspace.paths,
                synced_commits: &stale,
                dry_run: false,
            },
            &sandbox,
            &mut sink,
        ))
        .expect_err("a standalone apply that fails is not recoverable here");
    assert_eq!(error.code, StackErrorCode::HostedSyncFailed.code());
    assert!(error.message.contains("standalone rebuild"));
    assert_eq!(
        sandbox.applies().len(),
        2,
        "one retry and no more; the frontend was never attempted"
    );
}

/// The harness is staged only when `--harness-root` named one. Its absence
/// means the sandbox installs `axon-harness` from its pinned tag, which is a
/// different stack and not a root that failed to upload.
#[test]
fn the_harness_root_is_staged_only_when_it_was_named() {
    let workspace = Workspace::new();
    let roots = workspace.roots(true);
    let sandbox = FakeSandbox::new(&[]);

    let (report, _) = run(&workspace, &roots, &BTreeMap::new(), false, &sandbox);

    assert_eq!(report.applied.len(), 3);
    assert_eq!(report.applied[2].name, HARNESS_NAME);
    assert_eq!(
        sandbox.applies()[2]["repos"][0]["dest"],
        HARNESS_DEST,
        "the harness lands where the uv editable install expects it"
    );
    assert!(report.synced_commits.contains_key(HARNESS_NAME));
}

/// A frontend `.npmrc` travels on a side channel, **after** the apply: a
/// bundle carries only committed content, and `git clone` refuses a
/// destination that already holds a file, so an upload that ran first would
/// break the cold path it exists to serve. Its ownership is repaired because
/// the apply script's chown has already run by then.
#[test]
fn the_frontend_npmrc_is_uploaded_after_its_apply_and_chowned() {
    let workspace = Workspace::new();
    let roots = workspace.roots(false);
    std::fs::write(
        roots.frontend.join(".npmrc"),
        "//npm.pkg.github.com/:_authToken=${NPM_TOKEN}\n",
    )
    .unwrap();

    let sandbox = FakeSandbox::new(&[]);
    let (report, _) = run(&workspace, &roots, &BTreeMap::new(), false, &sandbox);
    assert!(report.npmrc_uploaded);

    let calls = sandbox.calls();
    let npmrc = calls
        .iter()
        .position(|(verb, request)| {
            verb == "bundle_push" && request["remote_path"] == format!("{FRONTEND_DEST}/.npmrc")
        })
        .expect("the side channel ran");
    assert_eq!(
        calls[npmrc].1["owner"], "daytona",
        "`process.exec` runs as root, so a file that arrives after the chown needs its own"
    );
    assert!(
        npmrc
            > calls
                .iter()
                .rposition(|(verb, _)| verb == "bundle_apply")
                .unwrap(),
        "`git clone` refuses a non-empty destination, so the upload must follow the apply"
    );
}

/// A root whose snapshot the sandbox already holds is skipped, not re-sent.
/// `git bundle create` would refuse the empty bundle anyway, and an apply of
/// nothing cannot fail usefully.
///
/// The record is seeded with each clean worktree's own `HEAD`, which is the
/// state that reaches this branch: a sandbox sitting at exactly the commit the
/// next snapshot would produce. After a *standalone* boot the sandbox holds a
/// parentless snapshot instead, so an unchanged worktree still sends a very
/// small thin bundle — that is `bundle.rs`'s shape contract, not a gap here.
#[test]
fn a_root_the_sandbox_already_holds_is_reported_unchanged() {
    let workspace = Workspace::new();
    let roots = workspace.roots(false);
    let mut held = BTreeMap::new();
    held.insert(CHECKOUT_NAME.to_owned(), head_of(&roots.checkout));
    held.insert(FRONTEND_NAME.to_owned(), head_of(&roots.frontend));

    let sandbox = FakeSandbox::new(&[]);
    let (report, events) = run(&workspace, &roots, &held, false, &sandbox);

    assert!(report.applied.is_empty());
    assert_eq!(report.unchanged, [CHECKOUT_NAME, FRONTEND_NAME]);
    assert!(
        sandbox.calls().is_empty(),
        "nothing changed, so nothing reached the sandbox"
    );
    for plan in events_named(&events, "hosted_sync_plan") {
        assert_eq!(plan["shape"], "unchanged");
        assert_eq!(plan["bytes"], 0);
    }
    assert_eq!(
        report.synced_commits, held,
        "an unchanged root keeps the prerequisite it already had"
    );
}

/// `--dry-run` reports the real plan — the real shape and the real byte count,
/// because the bundle is genuinely built host-side — and makes no call into
/// the sandbox at all.
#[test]
fn a_dry_run_reports_the_plan_and_calls_nothing() {
    let workspace = Workspace::new();
    let roots = workspace.roots(true);
    let sandbox = FakeSandbox::new(&[]);

    let (report, events) = run(&workspace, &roots, &BTreeMap::new(), true, &sandbox);

    assert!(sandbox.calls().is_empty(), "a dry run touches no sandbox");
    assert!(report.applied.is_empty());
    assert!(!report.npmrc_uploaded);
    assert!(
        report.synced_commits.is_empty(),
        "nothing was sent, so nothing may be recorded as held"
    );
    let plans = events_named(&events, "hosted_sync_plan");
    assert_eq!(plans.len(), 3);
    for plan in plans {
        assert_eq!(plan["shape"], "standalone");
        assert!(plan["bytes"].as_u64().unwrap() > 0, "the size is measured");
    }
    assert!(events_named(&events, "hosted_sync_applied").is_empty());
}
