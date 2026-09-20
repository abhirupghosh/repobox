//! Staging the three host worktrees into a running Daytona sandbox.
//!
//! The mechanism is `bundle.rs`'s: each root is committed to a side object
//! store without touching the developer's repository, bundled, uploaded, and
//! applied in the sandbox with `git clone` on a cold destination or
//! `git fetch` plus `reset --hard` on a warm one. This module is the part that
//! decides *which shape* each bundle takes, drives the two sidecar verbs, and
//! records what the sandbox ended up holding.
//!
//! **The prerequisite is read, never guessed.** A thin bundle is
//! `^prerequisite..snap`, and it is correct only if the sandbox really has
//! that commit. The single source for that claim is the launch record's
//! [`synced_commits`], written by the sync that put it there — so a freshly
//! created sandbox has an empty map and every root goes standalone, and a
//! resumed one goes thin. Inferring the prerequisite from the worktree's own
//! history instead would send a 5 MiB bundle to a sandbox that has never seen
//! its base, and `git bundle verify` would be the first thing to notice.
//!
//! **The recovery is one retry and no reconciliation.** If the sandbox refuses
//! the thin bundle, the apply script exits [`APPLY_PREREQUISITE_MISSING`] and
//! this module rebuilds the same snapshot standalone and applies it once. That
//! is the whole error story: a standalone bundle needs nothing to already be
//! there, so there is no state to reason about and no second fallback to
//! design. A standalone apply that *also* fails is a real failure and is
//! raised as [`StackErrorCode::HostedSyncFailed`].
//!
//! **The `.npmrc` travels separately, and afterwards.** A bundle carries only
//! committed content and `**/.npmrc` is in the shared ignore list, so the
//! frontend's file needs a side channel — the same exclude-then-re-add
//! two-step Modal's image bake does. It has to run *after* the apply rather
//! than before it: `git clone` refuses a destination that already holds a
//! file, so an upload that ran first would break the cold path it was meant to
//! serve.
//!
//! **The transport is a parameter.** [`SyncTransport`] exists because the only
//! other seam is `REPOBOX_DAYTONA_SIDECAR`, an environment variable, and this
//! workspace sets `unsafe_code = "forbid"` — which rules out `set_var` from a
//! test. A sync whose first boot, warm re-boot and prerequisite retry were
//! provable only against a live billed sandbox would be provable by nothing
//! that runs in CI, and those three paths are the whole design.
//!
//! [`synced_commits`]: repobox_runtime_hosted::record::HostedRecord::synced_commits

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use repobox_core::Result;
use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_hosted::bundle::{
    self, APPLY_HEAD_MARKER, APPLY_PREREQUISITE_MISSING, BundleError, BundleFile, BundleShape,
    SANDBOX_USER, SnapshotCommit,
};
use repobox_runtime_hosted::roots::HostedRoots;

use crate::sidecar;

/// Where each of the three roots lands inside the sandbox.
///
/// Absolute and fixed. The supervisor script, the nginx config and the uv
/// workspace all name these paths, so a configurable destination would be an
/// argument nobody inside the sandbox could read.
pub const CHECKOUT_DEST: &str = "/workspace/platform";
pub const FRONTEND_DEST: &str = "/workspace/neura-frontend";
pub const HARNESS_DEST: &str = "/workspace/neura-harness";

/// The short names a record's `synced_commits` is keyed by, and the file names
/// bundles take. They are the repository names, not the destinations, because
/// a destination is where a sandbox happens to put a checkout and a name is
/// what the record means.
pub const CHECKOUT_NAME: &str = "platform";
pub const FRONTEND_NAME: &str = "neura-frontend";
pub const HARNESS_NAME: &str = "neura-harness";

/// Where uploaded bundles land in the sandbox.
///
/// Under `/tmp` on purpose: a bundle is inert the moment its apply has run,
/// and one left under `/workspace` would sit inside a tree the next
/// `git status` reports on.
const REMOTE_BUNDLE_DIR: &str = "/tmp/repobox-bundles";

/// How long a host-side bundle or snapshot store survives untouched.
///
/// Generous, because the cost of sweeping too eagerly is asymmetric: a swept
/// bundle costs a rebuild, but a swept *store* costs every later boot of that
/// worktree a standalone bundle — 46 MiB instead of 5 MiB — and nothing
/// reports that it happened.
const SWEEP_AFTER: Duration = Duration::from_hours(14 * 24);

/// Receives one already-composed event as the sync reaches it.
///
/// Fallible, unlike the log sinks in this crate: these events are the only
/// account of what a launch sent, and a caller whose own write failed has not
/// reported the sync at all. Streaming rather than returning them is what lets
/// `hosted_sync_plan` reach an agent *before* a 46 MiB upload rather than
/// after it.
pub type SyncSink<'a> = &'a mut (dyn FnMut(&str, serde_json::Value) -> Result<()> + Send);

/// How this module reaches the sandbox.
///
/// One method, because the sync speaks exactly two verbs and both go through
/// the same request-and-response shape. See the module docs for why this is a
/// parameter rather than the sidecar called directly.
#[async_trait::async_trait]
pub trait SyncTransport: Send + Sync {
    async fn invoke(&self, verb: &str, request: &serde_json::Value) -> Result<serde_json::Value>;
}

/// The real transport: the Daytona sidecar, one short-lived process per verb.
pub struct SidecarTransport;

#[async_trait::async_trait]
impl SyncTransport for SidecarTransport {
    async fn invoke(&self, verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
        sidecar::invoke(verb, request).await
    }
}

/// One root, resolved to what it is called and where it goes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncTarget {
    pub name: &'static str,
    pub root: PathBuf,
    pub dest: &'static str,
}

/// The roots this launch stages, in the order they are sent.
///
/// The backend first because it is the one the supervisor waits on, and the
/// harness last because it is optional: `--harness-root` absent means the
/// sandbox installs `axon-harness` from its pinned tag, which is a different
/// stack rather than a defaulted one, so there is nothing to upload.
pub fn targets(roots: &HostedRoots) -> Vec<SyncTarget> {
    let mut targets = vec![
        SyncTarget {
            name: CHECKOUT_NAME,
            root: roots.checkout.clone(),
            dest: CHECKOUT_DEST,
        },
        SyncTarget {
            name: FRONTEND_NAME,
            root: roots.frontend.clone(),
            dest: FRONTEND_DEST,
        },
    ];
    if let Some(harness) = &roots.harness {
        targets.push(SyncTarget {
            name: HARNESS_NAME,
            root: harness.clone(),
            dest: HARNESS_DEST,
        });
    }
    targets
}

/// What the sync was asked to do.
#[derive(Clone, Copy, Debug)]
pub struct SyncRequest<'a> {
    pub sandbox_id: &'a str,
    pub roots: &'a HostedRoots,
    pub paths: &'a RepoboxPaths,
    /// The launch record's `synced_commits`. Empty for a sandbox that was just
    /// created, which is what makes its first boot standalone.
    pub synced_commits: &'a BTreeMap<String, String>,
    /// Compose and report every plan, and make no sidecar call at all.
    pub dry_run: bool,
}

/// One root, applied.
#[derive(Clone, Debug)]
pub struct SyncedRepo {
    pub name: String,
    /// The commit the sandbox reported after the apply, read from the script's
    /// marker line rather than assumed from the bundle. They agree — the apply
    /// resets to the bundle's ref — and recording the *observed* one is what
    /// makes the next boot's prerequisite a fact rather than an expectation.
    pub head: String,
    /// `clone` or `fetch`, as the sandbox reported it.
    pub mode: String,
    pub shape: BundleShape,
    pub bytes: u64,
    pub elapsed_ms: u64,
    /// Whether a thin bundle was refused and a standalone one retried.
    pub retried_standalone: bool,
}

/// What one sync did, across every root.
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    pub applied: Vec<SyncedRepo>,
    /// Roots whose snapshot already matched what the sandbox holds. Named
    /// rather than folded into `applied`, because "nothing changed" and "a
    /// bundle landed" are different answers to "is my edit in there".
    pub unchanged: Vec<String>,
    /// The commits to write back onto the record, including the entries for
    /// unchanged roots that were carried through untouched.
    pub synced_commits: BTreeMap<String, String>,
    /// `true` when the frontend `.npmrc` side channel ran.
    pub npmrc_uploaded: bool,
}

/// Stage every root of `request` into the sandbox.
///
/// The report's `synced_commits` is what the caller must persist: a launch
/// that applied a bundle and then failed to write the record would send a thin
/// bundle next time against a prerequisite the record does not name, and the
/// sandbox would refuse it — recoverable, but a 46 MiB recovery.
pub async fn sync_worktrees(
    request: SyncRequest<'_>,
    transport: &dyn SyncTransport,
    sink: SyncSink<'_>,
) -> Result<SyncReport> {
    let mut report = SyncReport {
        synced_commits: request.synced_commits.clone(),
        ..SyncReport::default()
    };
    for target in targets(request.roots) {
        match sync_one(&request, &target, transport, sink).await? {
            Some(repo) => {
                report
                    .synced_commits
                    .insert(repo.name.clone(), repo.head.clone());
                if target.name == FRONTEND_NAME && push_npmrc(&request, &target, transport).await? {
                    report.npmrc_uploaded = true;
                }
                report.applied.push(repo);
            }
            None => report.unchanged.push(target.name.to_owned()),
        }
    }
    sweep(request.paths);
    Ok(report)
}

/// `None` when nothing needed to be sent, which includes every root under
/// `--dry-run`.
async fn sync_one(
    request: &SyncRequest<'_>,
    target: &SyncTarget,
    transport: &dyn SyncTransport,
    sink: SyncSink<'_>,
) -> Result<Option<SyncedRepo>> {
    let started = Instant::now();
    let snapshot = bundle::snapshot_commit_in(
        &target.root,
        target.name,
        &bundle::snapshot_store_base(request.paths),
    )?;
    let prerequisite = request.synced_commits.get(target.name).cloned();
    let out_dir = bundle::bundle_directory(request.paths, crate::PROVIDER);

    let (mut file, mut fallback) =
        match bundle::create_bundle(&snapshot.spec(&target.root, prerequisite.clone()), &out_dir) {
            Ok(file) => (file, None),
            // The sandbox is already at this exact tree. Skipping is the correct
            // response and not a retry: `git bundle create` would refuse the empty
            // bundle anyway, and an apply of nothing is an apply that cannot fail
            // usefully.
            Err(BundleError::NothingToTransfer { commit }) => {
                sink(
                    "hosted_sync_plan",
                    serde_json::json!({
                        "repo": target.name,
                        "shape": "unchanged",
                        "bytes": 0,
                        "commit": commit,
                        "dirty": snapshot.tree_dirty,
                        "dest": target.dest,
                    }),
                )?;
                return Ok(None);
            }
            // The *host* cannot resolve the prerequisite the record names: the
            // snapshot store holding it was swept, or the record was written by a
            // machine this one is not. `sweep_snapshot_stores` promises that
            // losing a store costs a larger bundle and never correctness, and this
            // is where that promise is kept — build standalone rather than fail a
            // launch over a cache directory.
            Err(BundleError::Git { .. }) if prerequisite.is_some() => (
                bundle::create_bundle(&snapshot.spec(&target.root, None), &out_dir)?,
                Some(PREREQUISITE_UNRESOLVABLE),
            ),
            Err(error) => return Err(error.into()),
        };
    sink(
        "hosted_sync_plan",
        plan_event(target, &snapshot, &file, fallback),
    )?;
    if request.dry_run {
        return Ok(None);
    }

    let mut retried_standalone = false;
    let mut applied = push_and_apply(request, target, &file, transport).await?;
    if applied.prerequisite_missing() {
        // The sandbox does not have what the record said it had. Rebuild
        // without a prerequisite and apply once; a standalone bundle needs
        // nothing to already be there, so there is nothing left to fall back
        // to and nothing to reconcile.
        retried_standalone = true;
        fallback = Some(PREREQUISITE_MISSING);
        file = bundle::create_bundle(&snapshot.spec(&target.root, None), &out_dir)?;
        sink(
            "hosted_sync_plan",
            plan_event(target, &snapshot, &file, fallback),
        )?;
        applied = push_and_apply(request, target, &file, transport).await?;
    }
    let head = applied.landed(target, retried_standalone)?;
    let repo = SyncedRepo {
        name: target.name.to_owned(),
        head,
        mode: applied.mode.clone().unwrap_or_else(|| "unknown".to_owned()),
        shape: file.shape,
        bytes: file.bytes,
        elapsed_ms: elapsed_ms(started),
        retried_standalone,
    };
    sink(
        "hosted_sync_applied",
        serde_json::json!({
            "repo": repo.name,
            "head": repo.head,
            "mode": repo.mode,
            "elapsed_ms": repo.elapsed_ms,
            "shape": shape_token(repo.shape),
            "bytes": repo.bytes,
            "retried_standalone": repo.retried_standalone,
        }),
    )?;
    Ok(Some(repo))
}

/// The record named a prerequisite the *host* could not resolve — a swept
/// snapshot store, or a record another machine wrote.
pub const PREREQUISITE_UNRESOLVABLE: &str = "prerequisite_unresolvable";
/// The record named a prerequisite the *sandbox* does not hold.
pub const PREREQUISITE_MISSING: &str = "prerequisite_missing";

fn plan_event(
    target: &SyncTarget,
    snapshot: &SnapshotCommit,
    file: &BundleFile,
    fallback: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "repo": target.name,
        "shape": shape_token(file.shape),
        "bytes": file.bytes,
        // The commit the sandbox will land on, which for the standalone shape
        // is the parentless snapshot and NOT the worktree's HEAD. `head` is
        // reported beside it so an operator can still see the sha they know.
        "commit": file.commit,
        "dirty": snapshot.tree_dirty,
        "head": snapshot.head,
        "branch": snapshot.branch,
        "prerequisite": file.prerequisite,
        // Why a standalone bundle is being sent although the record named a
        // prerequisite. Null on every ordinary plan, and named rather than
        // inferred from a shape that "should" have been thin: the two causes
        // have different remedies, and one of them is a cache this host swept.
        "fallback": fallback,
        "dest": target.dest,
        "root": target.root,
    })
}

pub const fn shape_token(shape: BundleShape) -> &'static str {
    match shape {
        BundleShape::Standalone => "standalone",
        BundleShape::Thin => "thin",
    }
}

/// One repository's apply, as the sandbox reported it.
struct Applied {
    exit_code: Option<i64>,
    head: Option<String>,
    mode: Option<String>,
    output: String,
}

impl Applied {
    /// Whether this is the one failure the host recovers from by itself.
    fn prerequisite_missing(&self) -> bool {
        self.exit_code == Some(i64::from(APPLY_PREREQUISITE_MISSING))
    }

    /// The commit the sandbox landed on, or the refusal.
    ///
    /// A non-zero exit and an absent head are the same refusal deliberately: a
    /// failed apply prints no marker line, and an apply that "succeeded"
    /// without one has not proven it did anything. Accepting either would let
    /// a record claim a prerequisite the sandbox does not hold, which is the
    /// failure this whole module is arranged to make impossible.
    fn landed(&self, target: &SyncTarget, retried: bool) -> Result<String> {
        if self.exit_code == Some(0)
            && let Some(head) = self.head.as_deref().filter(|head| !head.is_empty())
        {
            return Ok(head.to_owned());
        }
        let retry = if retried {
            " even after a standalone rebuild and one retry"
        } else {
            ""
        };
        Err(StackErrorCode::HostedSyncFailed.error(format!(
            "applying `{name}` into `{dest}` inside the Daytona sandbox exited {exit}{retry} and reported no landed commit; the sandbox's copy of that repository is unchanged. Apply output: {output}",
            name = target.name,
            dest = target.dest,
            exit = self
                .exit_code
                .map_or_else(|| "an unreadable code".to_owned(), |code| code.to_string()),
            output = self.output.trim(),
        )))
    }
}

async fn push_and_apply(
    request: &SyncRequest<'_>,
    target: &SyncTarget,
    file: &BundleFile,
    transport: &dyn SyncTransport,
) -> Result<Applied> {
    let remote = format!("{REMOTE_BUNDLE_DIR}/{}.bundle", target.name);
    push(request.sandbox_id, &file.path, &remote, None, transport).await?;
    let response = transport
        .invoke(
            "bundle_apply",
            &serde_json::json!({
                "sandbox_id": request.sandbox_id,
                "marker": APPLY_HEAD_MARKER,
                "repos": [{
                    "name": target.name,
                    // Rendered here and carried, so the shell the sandbox runs and
                    // the exit codes the host branches on have one home.
                    "script": bundle::apply_script(target.name, &remote, target.dest),
                    "bundle": remote,
                    "dest": target.dest,
                }],
            }),
        )
        .await?;
    let entry = sidecar::payload(&response)
        .get("applied")
        .and_then(|applied| applied.get(0))
        .cloned()
        .ok_or_else(|| {
            StackErrorCode::HostedSyncFailed.error(format!(
                "the Daytona sidecar accepted the apply of `{}` and reported no result for it; nothing can be concluded about the sandbox's copy of that repository",
                target.name
            ))
        })?;
    Ok(Applied {
        exit_code: entry.get("exit_code").and_then(serde_json::Value::as_i64),
        head: entry
            .get("head")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        mode: entry
            .get("mode")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        output: entry
            .get("output")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

async fn push(
    sandbox_id: &str,
    local: &Path,
    remote: &str,
    owner: Option<&str>,
    transport: &dyn SyncTransport,
) -> Result<()> {
    transport
        .invoke(
            "bundle_push",
            &serde_json::json!({
                "sandbox_id": sandbox_id,
                "local_path": local,
                "remote_path": remote,
                "owner": owner,
            }),
        )
        .await
        .map(|_| ())
}

/// The frontend `.npmrc`, uploaded after its apply.
///
/// Its ownership is repaired explicitly: the apply script chowns the tree it
/// created, and a file that arrives afterwards lands `root:root` outside that
/// chown, which is `fatal: detected dubious ownership` waiting to happen the
/// first time anyone runs `bun install` from the web terminal.
///
/// Absence is silence, not a refusal. The file is a credential configuration
/// that many checkouts simply do not have, and the launch it would break fails
/// later with npm's own wording, which is clearer than a refusal here guessing
/// that this checkout needed one.
async fn push_npmrc(
    request: &SyncRequest<'_>,
    target: &SyncTarget,
    transport: &dyn SyncTransport,
) -> Result<bool> {
    let npmrc = target.root.join(".npmrc");
    if request.dry_run || !npmrc.is_file() {
        return Ok(false);
    }
    push(
        request.sandbox_id,
        &npmrc,
        &format!("{}/.npmrc", target.dest),
        Some(SANDBOX_USER),
        transport,
    )
    .await?;
    Ok(true)
}

/// Clear the host-side bundles and snapshot stores nothing has touched.
///
/// Best effort, like every sweep in this crate: a launch that synced three
/// worktrees must not fail because a stale file could not be unlinked.
fn sweep(paths: &RepoboxPaths) {
    let _ = bundle::sweep_bundles(
        &bundle::bundle_directory(paths, crate::PROVIDER),
        SWEEP_AFTER,
    );
    let _ = bundle::sweep_snapshot_stores(&bundle::snapshot_store_base(paths), SWEEP_AFTER);
}

/// Saturating, because an elapsed time that overflowed a `u64` of
/// milliseconds is a clock that moved, and reporting `u64::MAX` is more honest
/// than panicking inside a successful sync.
fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use repobox_runtime_hosted::roots::FrontendRootSource;

    fn roots(harness: Option<&str>) -> HostedRoots {
        HostedRoots {
            checkout: PathBuf::from("/w/platform"),
            frontend: PathBuf::from("/w/neura-frontend"),
            frontend_source: FrontendRootSource::Sibling,
            harness: harness.map(PathBuf::from),
        }
    }

    /// The harness is staged only when a flag named it: absent means the
    /// sandbox installs `axon-harness` from its pinned tag, which is a
    /// different stack and not a root that failed to upload.
    #[test]
    fn the_harness_target_exists_only_when_a_root_was_named() {
        let without = targets(&roots(None));
        assert_eq!(
            without.iter().map(|target| target.name).collect::<Vec<_>>(),
            [CHECKOUT_NAME, FRONTEND_NAME]
        );
        let with = targets(&roots(Some("/w/neura-harness")));
        assert_eq!(with.len(), 3);
        assert_eq!(with[2].dest, HARNESS_DEST);
        assert_eq!(with[2].root, PathBuf::from("/w/neura-harness"));
    }

    /// Every destination is absolute and under `/workspace`: the supervisor,
    /// nginx and the uv workspace all name these paths literally.
    #[test]
    fn every_destination_is_an_absolute_workspace_path() {
        for target in targets(&roots(Some("/w/neura-harness"))) {
            assert!(
                target.dest.starts_with("/workspace/"),
                "{} lands outside /workspace",
                target.name
            );
        }
    }

    /// A non-zero apply and an apply with no marker line are the same refusal.
    /// Accepting either would let the record claim a prerequisite the sandbox
    /// does not hold.
    #[test]
    fn an_apply_without_a_landed_commit_is_refused_however_it_failed() {
        let target = &targets(&roots(None))[0];
        for applied in [
            Applied {
                exit_code: Some(65),
                head: None,
                mode: None,
                output: "fatal: not a repository".to_owned(),
            },
            Applied {
                exit_code: Some(0),
                head: None,
                mode: Some("fetch".to_owned()),
                output: String::new(),
            },
            Applied {
                exit_code: Some(0),
                head: Some(String::new()),
                mode: Some("fetch".to_owned()),
                output: String::new(),
            },
            Applied {
                exit_code: None,
                head: Some("abc".to_owned()),
                mode: Some("clone".to_owned()),
                output: String::new(),
            },
        ] {
            let error = applied
                .landed(target, false)
                .expect_err("an unproven apply is never a landed commit");
            assert_eq!(error.code, StackErrorCode::HostedSyncFailed.code());
            assert!(error.message.contains(CHECKOUT_NAME));
        }
        assert_eq!(
            Applied {
                exit_code: Some(0),
                head: Some("abc123".to_owned()),
                mode: Some("clone".to_owned()),
                output: String::new(),
            }
            .landed(target, false)
            .expect("a clean apply with a marker line"),
            "abc123"
        );
    }

    /// Only exit 64 is the self-healing one. Exit 65 is a verify that failed
    /// for some *other* reason, and re-sending 46 MiB for it would hide a
    /// broken destination behind a slow success.
    #[test]
    fn only_the_prerequisite_exit_triggers_the_standalone_retry() {
        let applied = |code: Option<i64>| Applied {
            exit_code: code,
            head: None,
            mode: None,
            output: String::new(),
        };
        assert!(applied(Some(64)).prerequisite_missing());
        for other in [None, Some(0), Some(1), Some(65), Some(128)] {
            assert!(!applied(other).prerequisite_missing(), "{other:?}");
        }
    }

    #[test]
    fn the_two_bundle_shapes_have_stable_wire_words() {
        assert_eq!(shape_token(BundleShape::Standalone), "standalone");
        assert_eq!(shape_token(BundleShape::Thin), "thin");
    }
}
