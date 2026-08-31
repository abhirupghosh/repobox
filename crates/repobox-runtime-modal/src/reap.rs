//! Machine-wide TTL reap for hosted Modal launch records (ADR 0001 §9).
//!
//! `stack prune` drives this. It is the named backstop for the bounded
//! double-bill window ADR 0001 §8 accepts: a create that fails without proving
//! its sandbox died deliberately leaves its record behind — holding the record
//! *and* the checkout lock would deadlock the checkout — and that record is the
//! only handle anything has on a sandbox that may still be billing.
//!
//! Three rules shape everything below.
//!
//! 1. **A record is the only terminate authority.** `Sandbox.list()` filtered by
//!    `purpose`/`host_id` tags is a recovery hint, never permission: this reap
//!    can only ever act on launches this machine holds a record for, and the
//!    sidecar reaches `Sandbox.list()` solely to resolve a recorded *name* into
//!    an id. Nothing is terminated on a tag match alone.
//! 2. **Unreadable state reaps nothing.** An un-enumerable tree is reported as
//!    `null`, never as a clean machine; an undecodable or undatable record is
//!    reported and left alone.
//! 3. **Removal is an identity operation.** Locks are released through
//!    [`CheckoutLock::release_recorded`], which is the same nonce-checked
//!    critical section `release` and `Drop` use. There is no second removal
//!    path, so a reap can never unlink a replacement lock by pathname.

use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use repobox_core::paths::RepoboxPaths;
use serde::Serialize;

use crate::allowlist::sweep_orphaned_hosted_secret_files;
use crate::lock::{CheckoutLock, CheckoutLockRef};
use crate::record::{delete_hosted_record, walk_hosted_records};
use crate::terminate_recorded;

/// Why a hosted record was or was not selected for reaping.
///
/// Precedence between a record's own TTL and `--older-than` is fixed here: a
/// record that can name its own `expires_at` is judged by it and by nothing
/// else, because that timestamp is the very timeout handed to `Sandbox.create`
/// and therefore the moment Modal itself expires the sandbox. `--older-than`
/// is the floor for records that cannot — it never shortens a live launch's
/// TTL, so `stack prune --older-than 0h` cannot be turned into a teardown of
/// running sandboxes. Ending a live launch is `stack down`'s job.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedReapSelection {
    /// The record's own `expires_at` has passed.
    Expired,
    /// No readable `expires_at`; the `--older-than` floor has passed since the
    /// recorded launch time.
    ExpiredByFloor,
    /// Inside its TTL, or inside the floor. Left alone.
    Live,
    /// Neither `expires_at` nor `launched_at` could be read, so nothing can
    /// date it. Never reaped; always reported.
    Undated,
    /// The file could not be read or decoded as JSON at all. Never reaped.
    Unreadable,
}

impl HostedReapSelection {
    /// Whether this classification reaps.
    pub fn selected(self) -> bool {
        matches!(self, Self::Expired | Self::ExpiredByFloor)
    }

    /// The stable token reported on `hosted_reap_planned`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::ExpiredByFloor => "expired_by_floor",
            Self::Live => "live",
            Self::Undated => "undated",
            Self::Unreadable => "unreadable",
        }
    }
}

/// One hosted record, classified.
#[derive(Clone, Debug, Serialize)]
pub struct HostedReapPlan {
    pub launch_id: String,
    /// `None` for a reservation whose `Sandbox.create` never returned an id.
    pub sandbox_id: Option<String>,
    pub sandbox_name: Option<String>,
    pub workspace_id: Option<String>,
    pub environment: Option<String>,
    /// The machine that launched it. Reported, never a gate: a record in this
    /// machine's state directory is this machine's to act on, and the launch id
    /// — not `host_id`, which every workspace on one laptop shares — is what
    /// distinguishes one launch from another.
    pub host_id: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub reason: HostedReapSelection,
    pub selected: bool,
    /// Whether this launch ever proved a sandbox id. An unproven reservation is
    /// the failed-create case ADR 0001 §8 leaves behind.
    pub proven: bool,
    /// Always `false`. Host Xata provisioning was never written (ADR 0001 A4
    /// refuses `--branch postgres` under `--hosted modal` until it is), so no
    /// hosted record owns a branch for this reap to delete. Reported anyway
    /// because ADR 0001 §10 pins the field on `hosted_reap_planned`, and a
    /// reader has to be able to tell "no owned branch" from "not reported".
    pub owned_xata: bool,
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    checkout_lock: Option<CheckoutLockRef>,
}

/// What reaping one selected record actually did.
#[derive(Clone, Debug, Serialize)]
pub struct HostedReapOutcome {
    pub launch_id: String,
    /// The id the sidecar proved, which for an unproven reservation is the one
    /// its name resolved to. `None` when nothing proved an id.
    pub sandbox_id: Option<String>,
    /// The id was proven and there was nothing left to terminate.
    pub already_gone: bool,
    pub record_deleted: bool,
    /// What the checkout-lock release found: a [`crate::lock::CheckoutLockRelease`]
    /// token, or `unrecorded` when the record named no resolvable lock, or
    /// `not_attempted` when the record was kept and so was its lock.
    pub lock_release: String,
    /// Why Modal could not be made to prove this sandbox is gone. The sandbox
    /// may keep billing until its own timeout. Bounded and already redacted.
    pub unproven: Option<String>,
}

/// The result of a reap pass, planned and (unless this was a dry run) executed.
#[derive(Clone, Debug, Serialize)]
pub struct HostedReapReport {
    /// Every hosted record on this machine, classified — or `null` when the
    /// state tree could not be enumerated. Never a fake empty list: an
    /// unreadable directory is not a clean machine.
    pub planned: Option<Vec<HostedReapPlan>>,
    /// What each selected record's reap did, or `null` on a dry run. A dry run
    /// performs no reap, which is not the same as performing one that reaped
    /// nothing.
    pub reaped: Option<Vec<HostedReapOutcome>>,
    /// Orphaned 0600 secret bundles swept after the records were deleted, or
    /// `null` on a dry run.
    pub orphaned_secret_bundles: Option<usize>,
    /// Honest, secret-free notes: what could not be read, and what could not be
    /// proven.
    pub notes: Vec<String>,
}

impl HostedReapReport {
    /// The records this pass selected, in plan order.
    fn selected(&self) -> impl Iterator<Item = &HostedReapPlan> {
        self.planned.iter().flatten().filter(|plan| plan.selected)
    }

    /// Rows to emit as `hosted_reap_planned`.
    pub fn planned_rows(&self) -> Vec<&HostedReapPlan> {
        self.selected().collect()
    }
}

/// Classify every hosted record on this machine against its TTL.
///
/// Reads only. `now` is a parameter so a test can place a record on either side
/// of its own `expires_at` without sleeping.
pub fn plan_hosted_reap(
    paths: &RepoboxPaths,
    older_than: Duration,
    now: DateTime<Utc>,
) -> HostedReapReport {
    let Some(files) = walk_hosted_records(paths) else {
        return HostedReapReport {
            planned: None,
            reaped: None,
            orphaned_secret_bundles: None,
            notes: vec![
                "the hosted record tree could not be enumerated, so nothing was classified or reaped"
                    .to_owned(),
            ],
        };
    };
    let mut planned = files
        .into_iter()
        .map(|file| classify(&file.launch_id, file.path, older_than, now))
        .collect::<Vec<_>>();
    planned.sort_by(|left, right| left.launch_id.cmp(&right.launch_id));
    let notes = planned
        .iter()
        .filter_map(|plan| match plan.reason {
            HostedReapSelection::Unreadable => Some(format!(
                "hosted record `{}` could not be read or decoded, so it was left alone",
                plan.launch_id
            )),
            HostedReapSelection::Undated => Some(format!(
                "hosted record `{}` carries no readable launch or expiry time, so it was left alone",
                plan.launch_id
            )),
            _ => None,
        })
        .collect();
    HostedReapReport {
        planned: Some(planned),
        reaped: None,
        orphaned_secret_bundles: None,
        notes,
    }
}

/// Execute a plan: terminate what it selected, delete those records, release
/// the locks they named, then sweep the secret bundles they orphaned.
///
/// Never called on a dry run, which is what makes "a dry run touches nothing"
/// a structural property rather than a promise each branch has to keep.
pub async fn reap_hosted_records(
    paths: &RepoboxPaths,
    mut report: HostedReapReport,
) -> HostedReapReport {
    let mut reaped = Vec::new();
    let mut notes = Vec::new();
    for plan in report.selected() {
        let outcome = reap_one(paths, plan).await;
        if let Some(reason) = &outcome.unproven {
            notes.push(format!(
                "hosted sandbox `{}` was not proven terminated ({reason}); it may keep billing until its own timeout",
                plan.sandbox_name.as_deref().unwrap_or(&plan.launch_id)
            ));
        }
        reaped.push(outcome);
    }
    report.notes.extend(notes);
    // After the deletions: a bundle is an orphan exactly when no record claims
    // its launch id, so sweeping first would spare the bundles this pass is
    // about to orphan and leave them for the next run.
    report.orphaned_secret_bundles = Some(sweep_orphaned_hosted_secret_files(paths));
    report.reaped = Some(reaped);
    report
}

/// Terminate, delete, and unlock one selected record.
async fn reap_one(paths: &RepoboxPaths, plan: &HostedReapPlan) -> HostedReapOutcome {
    let termination = terminate_selected(plan).await;
    // The two failure policies differ, and deliberately.
    //
    // A *proven* record names a sandbox id: that id stays a usable handle for
    // the next prune, so a terminate that failed for a control-plane reason
    // (expired token, no network, a refusing sidecar) must not be allowed to
    // erase it. ADR 0001 §9: do not mark a record down without an SDK
    // terminate when `from_id` still exists. The record and its lock stay.
    //
    // An *unproven reservation* names only a sandbox name, and the sidecar's
    // recovery ladder — `Sandbox.list()` then `Sandbox.from_name` — has just
    // been run against it and found nothing. Past its own TTL, which is the
    // timeout `Sandbox.create` was given, Modal has already expired whatever
    // that name referred to. Keeping the record would wedge the checkout lock
    // it holds forever, which is the deadlock the 2026-08-30 audit reproduced.
    // It is deleted, and what could not be proven is reported.
    let keep_record = termination.unproven.is_some() && plan.proven;
    let mut outcome = HostedReapOutcome {
        launch_id: plan.launch_id.clone(),
        sandbox_id: termination.sandbox_id,
        already_gone: termination.already_gone,
        record_deleted: false,
        lock_release: "not_attempted".to_owned(),
        unproven: termination.unproven,
    };
    if keep_record {
        return outcome;
    }
    match delete_hosted_record(&plan.path) {
        Ok(()) => outcome.record_deleted = true,
        Err(error) => {
            // The record survives, so the lock must too: releasing a lock whose
            // record is still on disk would let a second launch take the
            // checkout while the first is still recorded as holding it.
            outcome.unproven = Some(match outcome.unproven {
                Some(reason) => {
                    format!("{reason}; the record could not be deleted: {}", error.code)
                }
                None => format!("the record could not be deleted: {}", error.code),
            });
            return outcome;
        }
    }
    outcome.lock_release = release_recorded_lock(paths, plan.checkout_lock.as_ref());
    outcome
}

/// Release the checkout lock this record named, through the shared
/// identity-checked removal path.
fn release_recorded_lock(paths: &RepoboxPaths, reference: Option<&CheckoutLockRef>) -> String {
    let Some(reference) = reference else {
        return "unrecorded".to_owned();
    };
    match CheckoutLock::release_recorded(paths, reference) {
        Ok(Some(release)) => release.as_str().to_owned(),
        // The reference named no resolvable lock: nothing was read, nothing
        // was touched. Same report as a record that named none at all.
        Ok(None) => "unrecorded".to_owned(),
        Err(error) => format!("failed:{}", error.code),
    }
}

/// What the sidecar could be made to prove about one selected record.
struct Termination {
    sandbox_id: Option<String>,
    already_gone: bool,
    unproven: Option<String>,
}

async fn terminate_selected(plan: &HostedReapPlan) -> Termination {
    if plan.sandbox_id.is_none() && plan.sandbox_name.is_none() {
        return Termination {
            sandbox_id: None,
            already_gone: false,
            unproven: Some("the record named neither a sandbox id nor a sandbox name".to_owned()),
        };
    }
    match terminate_recorded(&terminate_request(plan)).await {
        // The proven id, not the recorded one: for a reservation the record
        // never held an id, and the one its name resolved to is the only
        // evidence this reap will ever have that the sandbox existed.
        Ok(proof) => Termination {
            sandbox_id: Some(proof.sandbox_id),
            already_gone: proof.already_gone,
            unproven: None,
        },
        Err(reason) => Termination {
            sandbox_id: plan.sandbox_id.clone(),
            already_gone: false,
            unproven: Some(reason),
        },
    }
}

/// The terminate request for one record.
///
/// Deliberately not the launch path's `sidecar_request`: that one describes a
/// *create* — repo root, frontend root, db mode, image timeouts — and a
/// machine-wide reap stands in no checkout, so it has none of those and must
/// not invent them. The terminate verb reads `sandbox_id`, and when that is
/// null falls back to `sandbox_name` through its recovery ladder.
fn terminate_request(plan: &HostedReapPlan) -> serde_json::Value {
    serde_json::json!({
        "launch_id": plan.launch_id,
        "sandbox_id": plan.sandbox_id,
        "sandbox_name": plan.sandbox_name,
        "workspace_id": plan.workspace_id,
        "environment": plan.environment,
        "host_id": plan.host_id,
    })
}

/// Read one record leniently and date it.
///
/// A strict `HostedRecord` decode would make every schema change a reap
/// outage: a record written by a newer build, or one missing a field this build
/// requires, would fail to parse, count as unreadable, and therefore never be
/// reaped — so one unknown field could strand every checkout lock on the
/// machine behind a record nothing will ever clear. Reading the handful of
/// fields the reap actually needs, each optional, keeps a record reapable for
/// exactly as long as it can still be dated.
fn classify(
    launch_id: &str,
    path: PathBuf,
    older_than: Duration,
    now: DateTime<Utc>,
) -> HostedReapPlan {
    let body = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let Some(body) = body else {
        return HostedReapPlan {
            launch_id: launch_id.to_owned(),
            sandbox_id: None,
            sandbox_name: None,
            workspace_id: None,
            environment: None,
            host_id: None,
            expires_at: None,
            reason: HostedReapSelection::Unreadable,
            selected: false,
            proven: false,
            owned_xata: false,
            path,
            checkout_lock: None,
        };
    };
    let expires_at = timestamp(&body, "expires_at");
    let launched_at = timestamp(&body, "launched_at");
    let reason = if let Some(expires_at) = expires_at {
        // The record's own TTL governs, alone. `--older-than` is not consulted:
        // it must never be able to shorten a live launch's TTL.
        if now >= expires_at {
            HostedReapSelection::Expired
        } else {
            HostedReapSelection::Live
        }
    } else if let Some(launched_at) = launched_at {
        // No expiry to read, so the floor decides.
        if now - launched_at >= older_than {
            HostedReapSelection::ExpiredByFloor
        } else {
            HostedReapSelection::Live
        }
    } else {
        HostedReapSelection::Undated
    };
    let sandbox_id = text(&body, "sandbox_id");
    HostedReapPlan {
        launch_id: launch_id.to_owned(),
        proven: sandbox_id.is_some(),
        sandbox_id,
        sandbox_name: text(&body, "sandbox_name"),
        workspace_id: text(&body, "workspace_id"),
        environment: text(&body, "environment"),
        host_id: text(&body, "host_id"),
        expires_at,
        reason,
        selected: reason.selected(),
        owned_xata: false,
        path,
        checkout_lock: body
            .get("checkout_lock")
            .and_then(|value| serde_json::from_value::<CheckoutLockRef>(value.clone()).ok()),
    }
}

/// A non-empty string field, or `None`.
fn text(body: &serde_json::Value, field: &str) -> Option<String> {
    body.get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn timestamp(body: &serde_json::Value, field: &str) -> Option<DateTime<Utc>> {
    body.get(field)
        .and_then(serde_json::Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|value| value.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::{HostedReapSelection, plan_hosted_reap, release_recorded_lock, terminate_request};
    use crate::lock::{CheckoutLock, CheckoutLockRef};
    use crate::record::{HostedRecord, record_path, write_hosted_record};
    use chrono::{Duration, Utc};
    use repobox_core::paths::RepoboxPaths;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    const ENVIRONMENT: &str = "feature/reap";

    fn paths(root: &Path) -> RepoboxPaths {
        RepoboxPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        }
    }

    fn workspace() -> Uuid {
        Uuid::parse_str("0a6d2cb9-23ea-4b7f-a74f-70855a32e681").unwrap()
    }

    /// Write a record whose body is exactly `body`, bypassing `HostedRecord`
    /// so a test can produce the shapes a strict encoder cannot: a missing
    /// field, an unknown one, a truncated file.
    fn seed_raw(paths: &RepoboxPaths, launch_id: &str, body: &[u8]) -> PathBuf {
        let path = record_path(paths, workspace(), ENVIRONMENT, launch_id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    fn seed_record(paths: &RepoboxPaths, launch_id: &str, expires_in: Duration) -> HostedRecord {
        let mut record =
            HostedRecord::reservation(format!("rbx-{launch_id}"), workspace(), ENVIRONMENT);
        record.sandbox_id = Some(format!("sb-{launch_id}"));
        record.expires_at = Utc::now() + expires_in;
        write_hosted_record(
            &record_path(paths, workspace(), ENVIRONMENT, launch_id),
            &record,
        )
        .expect("seed record");
        record
    }

    /// Every file under `root`, with its bytes. The state-tree diff the live
    /// gate uses to prove a dry run touched nothing.
    fn state_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut tree = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(directory) = stack.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(bytes) = fs::read(&path) {
                    tree.insert(path, bytes);
                }
            }
        }
        tree
    }

    fn plan_reasons(
        paths: &RepoboxPaths,
        older_than: Duration,
    ) -> BTreeMap<String, HostedReapSelection> {
        plan_hosted_reap(paths, older_than, Utc::now())
            .planned
            .expect("an enumerable tree plans a list")
            .into_iter()
            .map(|plan| (plan.launch_id, plan.reason))
            .collect()
    }

    /// The precedence the contract documents: a record that can name its own
    /// `expires_at` is judged by that and nothing else, so `--older-than 0h`
    /// cannot be turned into a teardown of a running sandbox.
    #[test]
    fn a_records_own_expiry_governs_and_the_floor_never_shortens_it() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        seed_record(&paths, "live", Duration::hours(5));
        seed_record(&paths, "expired", -Duration::minutes(1));

        let zero_floor = plan_reasons(&paths, Duration::zero());
        assert_eq!(
            zero_floor.get("live"),
            Some(&HostedReapSelection::Live),
            "a floor of zero must not reap a launch that is inside its own TTL"
        );
        assert_eq!(
            zero_floor.get("expired"),
            Some(&HostedReapSelection::Expired)
        );

        let week_floor = plan_reasons(&paths, Duration::hours(168));
        assert_eq!(
            week_floor.get("expired"),
            Some(&HostedReapSelection::Expired),
            "a floor far longer than the TTL must not spare a record its own expiry condemns"
        );
    }

    /// `--older-than` is the floor for records that cannot date themselves.
    #[test]
    fn the_floor_dates_a_record_that_carries_no_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let launched_at = (Utc::now() - Duration::hours(100)).to_rfc3339();
        seed_raw(
            &paths,
            "no-expiry",
            format!(r#"{{"sandbox_id":"sb-1","launched_at":"{launched_at}"}}"#).as_bytes(),
        );

        assert_eq!(
            plan_reasons(&paths, Duration::hours(72)).get("no-expiry"),
            Some(&HostedReapSelection::ExpiredByFloor)
        );
        assert_eq!(
            plan_reasons(&paths, Duration::hours(168)).get("no-expiry"),
            Some(&HostedReapSelection::Live),
            "inside the floor, a record with no expiry of its own survives"
        );
    }

    /// Two shapes that must never be reaped, and must never be silent.
    #[test]
    fn undatable_and_undecodable_records_are_reported_and_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        seed_raw(&paths, "undated", br#"{"sandbox_id":"sb-1"}"#);
        seed_raw(&paths, "garbage", b"{ this is not json");

        let report = plan_hosted_reap(&paths, Duration::zero(), Utc::now());
        let reasons = report
            .planned
            .as_ref()
            .expect("tree")
            .iter()
            .map(|plan| (plan.launch_id.as_str(), plan.reason))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(reasons["undated"], HostedReapSelection::Undated);
        assert_eq!(reasons["garbage"], HostedReapSelection::Unreadable);
        assert!(
            report
                .planned
                .as_ref()
                .unwrap()
                .iter()
                .all(|plan| !plan.selected),
            "neither shape may be selected for reaping"
        );
        assert_eq!(
            report.notes.len(),
            2,
            "both must be reported: {:?}",
            report.notes
        );
    }

    /// An unreadable tree is not a clean machine.
    #[test]
    fn an_unenumerable_record_tree_plans_null_rather_than_empty() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        fs::create_dir_all(&paths.state_dir).unwrap();
        // A plain file where the workspace tree belongs: reading it fails with
        // something other than "absent", which must poison the whole pass.
        fs::write(paths.state_dir.join("workspaces"), "not a directory").unwrap();

        let report = plan_hosted_reap(&paths, Duration::zero(), Utc::now());
        assert!(
            report.planned.is_none(),
            "an un-enumerable tree must report null, never an empty list"
        );
        assert!(report.reaped.is_none());
        assert_eq!(report.notes.len(), 1);
    }

    /// Planning is the whole of `--dry-run`, so planning must not write.
    #[test]
    fn planning_touches_no_state() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        seed_record(&paths, "expired", -Duration::hours(1));
        seed_record(&paths, "live", Duration::hours(5));
        CheckoutLock::acquire(&paths, directory.path(), ENVIRONMENT)
            .expect("lock")
            .retain();

        let before = state_tree(&paths.state_dir);
        let report = plan_hosted_reap(&paths, Duration::zero(), Utc::now());
        let after = state_tree(&paths.state_dir);

        assert_eq!(
            report.planned_rows().len(),
            1,
            "the expired record is selected"
        );
        assert_eq!(
            before, after,
            "planning must not add, remove, or rewrite a byte"
        );
        assert!(report.reaped.is_none(), "a plan is not a reap");
        assert!(report.orphaned_secret_bundles.is_none());
    }

    /// The nonce/env discipline, proven across two checkouts on one machine
    /// running the *same* environment — the case where ownership alone cannot
    /// tell two locks apart.
    #[test]
    fn a_reap_releases_only_the_lock_its_own_record_named() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let mine = directory.path().join("mine");
        let theirs = directory.path().join("theirs");
        fs::create_dir_all(&mine).unwrap();
        fs::create_dir_all(&theirs).unwrap();

        let my_lock = CheckoutLock::acquire(&paths, &mine, ENVIRONMENT).expect("my lock");
        let my_reference = my_lock.identity();
        my_lock.retain();
        CheckoutLock::acquire(&paths, &theirs, ENVIRONMENT)
            .expect("their lock")
            .retain();

        assert_eq!(
            release_recorded_lock(&paths, Some(&my_reference)),
            "released"
        );
        assert!(!CheckoutLock::is_held(&paths, &mine));
        assert!(
            CheckoutLock::is_held(&paths, &theirs),
            "another checkout's lock must survive, same environment or not"
        );
    }

    /// A reference that cannot be trusted to name a lock deletes nothing —
    /// including one whose fingerprint tries to walk out of the locks
    /// directory, and one whose nonce is missing.
    #[test]
    fn an_unresolvable_lock_reference_touches_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let checkout = directory.path().join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        let lock = CheckoutLock::acquire(&paths, &checkout, ENVIRONMENT).expect("lock");
        let real = lock.identity();
        lock.retain();

        for reference in [
            CheckoutLockRef {
                fingerprint: "../../../../etc/passwd".to_owned(),
                nonce: real.nonce.clone(),
            },
            CheckoutLockRef {
                fingerprint: real.fingerprint.clone(),
                nonce: String::new(),
            },
            CheckoutLockRef {
                fingerprint: "NOTHEX".to_owned(),
                nonce: real.nonce.clone(),
            },
        ] {
            assert_eq!(
                release_recorded_lock(&paths, Some(&reference)),
                "unrecorded"
            );
        }
        assert_eq!(release_recorded_lock(&paths, None), "unrecorded");
        assert!(
            CheckoutLock::is_held(&paths, &checkout),
            "no unresolvable reference may release a live launch's lock"
        );

        // The control: the real reference does release it.
        assert_eq!(release_recorded_lock(&paths, Some(&real)), "released");
        assert!(!CheckoutLock::is_held(&paths, &checkout));
    }

    /// A launch record names its lock from the reservation onward, so a create
    /// that dies before it returns still leaves a reapable handle on both.
    #[test]
    fn a_recorded_lock_reference_round_trips_through_the_record() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let checkout = directory.path().join("checkout");
        fs::create_dir_all(&checkout).unwrap();
        let lock = CheckoutLock::acquire(&paths, &checkout, ENVIRONMENT).expect("lock");
        let mut record = HostedRecord::reservation("rbx-x", workspace(), ENVIRONMENT);
        record.expires_at = Utc::now() - Duration::hours(1);
        record.checkout_lock = Some(lock.identity());
        lock.retain();
        write_hosted_record(
            &record_path(&paths, workspace(), ENVIRONMENT, "reserved"),
            &record,
        )
        .unwrap();

        let planned = plan_hosted_reap(&paths, Duration::zero(), Utc::now())
            .planned
            .expect("tree");
        let [plan] = planned.as_slice() else {
            panic!("one record")
        };
        assert!(
            plan.selected && !plan.proven,
            "an expired reservation is selected and unproven"
        );
        assert_eq!(
            plan.checkout_lock.as_ref(),
            record.checkout_lock.as_ref(),
            "the reap must read back the exact lock identity the launch published"
        );
        assert_eq!(
            release_recorded_lock(&paths, plan.checkout_lock.as_ref()),
            "released"
        );
    }

    /// The terminate request is the terminate verb's inputs and nothing else:
    /// a machine-wide reap stands in no checkout, so it must not invent one.
    #[test]
    fn the_terminate_request_carries_no_checkout_shaped_fields() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        seed_record(&paths, "expired", -Duration::hours(1));
        let planned = plan_hosted_reap(&paths, Duration::zero(), Utc::now())
            .planned
            .expect("tree");
        let request = terminate_request(&planned[0]);

        assert_eq!(request["sandbox_id"], "sb-expired");
        assert_eq!(request["sandbox_name"], "rbx-expired");
        for absent in [
            "repo_root",
            "frontend_root",
            "db_mode",
            "stack",
            "timeout_seconds",
        ] {
            assert!(
                request.get(absent).is_none(),
                "a reap has no {absent} to report"
            );
        }
    }
}
