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

use crate::lock::{CheckoutLock, CheckoutLockRef};
use crate::record::{delete_hosted_record, walk_hosted_records};
use crate::secrets::sweep_orphaned_hosted_secret_files;

/// What a proven terminate established.
pub struct TerminateProof {
    /// The id the provider proved. For an unproven reservation this is the id
    /// its recorded *name* resolved to, which is the only moment that id is
    /// ever observed — the record never held one.
    pub sandbox_id: String,
    /// The id was proven and there was nothing behind it to terminate.
    pub already_gone: bool,
}

/// Why a recorded terminate could not be proven.
///
/// The code travels with the reason because the two say different things. A
/// `hosted_sidecar_failed` means the sidecar ran, reached the control plane,
/// and it answered — including "the recovery ladder found nothing". A
/// `hosted_sdk_unavailable` or `hosted_sidecar_timeout` means the call never
/// got that far, so it is evidence about this machine and none at all about a
/// sandbox. A caller deciding whether to delete a record has to be able to tell
/// those apart; a flattened string cannot.
pub struct TerminateFailure {
    /// The stable error code the sidecar layer raised.
    pub code: String,
    /// Bounded, already-redacted reason.
    pub reason: String,
}

impl TerminateFailure {
    /// Whether this failure is positive evidence that the sandbox is **gone**,
    /// as opposed to evidence that its fate could not be determined.
    ///
    /// Only one shape earns it: the sidecar's recovery ladder ran, the
    /// provider returned a readable inventory that did not contain the recorded
    /// name, and the by-name lookup agreed. Every other failure — an unreadable
    /// listing, a lookup that errored, a terminate that errored, a sidecar that
    /// died — leaves the question open, and an open question is not an answer
    /// of "absent".
    ///
    /// This is the same principle the Wave-1 orphaned-bundle sweep encodes: a
    /// directory it cannot enumerate is classified as *nothing to reap*, never
    /// as *nothing there*. Reading an unreadable inventory as absence is how a
    /// backstop against orphans becomes a source of them.
    pub fn proves_absence(&self) -> bool {
        self.code == "hosted_sandbox_absent"
    }
}

/// The provider's answer to "kill this recorded sandbox and prove it".
///
/// The reap owns the billing-safety policy — what counts as proof, what is
/// kept, what the `--older-than` floor means — and the provider owns only this
/// one question, so a second runtime cannot arrive with a second policy.
#[async_trait::async_trait]
pub trait TerminateRecorded: Sync {
    async fn terminate(
        &self,
        request: &serde_json::Value,
    ) -> std::result::Result<TerminateProof, TerminateFailure>;
}

/// Why a hosted record was or was not selected for reaping.
///
/// Precedence between a record's own TTL and `--older-than` is fixed here: a
/// record that can name its own expiry — `expires_at`, or `launched_at +
/// ttl_seconds` when `expires_at` cannot be read — is judged by it and by
/// nothing else, because that timestamp is the very timeout handed to
/// `Sandbox.create` and therefore the moment Modal itself expires the sandbox.
/// `--older-than` is the floor for records that cannot name one at all — it
/// never shortens a TTL this machine can still read, so `stack prune
/// --older-than 0h` cannot be turned into a teardown of running sandboxes whose
/// records are intact. Ending a live launch is `stack down`'s job.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedReapSelection {
    /// The record's own expiry has passed.
    Expired,
    /// The record names no readable expiry at all — neither `expires_at` nor
    /// `launched_at + ttl_seconds` — and the `--older-than` floor has passed
    /// since the recorded launch time. This is the only classification that can
    /// select a record whose remaining TTL is unknown, which is why it is
    /// reported under its own name.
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
    /// The expiry this classification used: the record's `expires_at`, or the
    /// `launched_at + ttl_seconds` it was derived from when `expires_at` could
    /// not be read. `None` when the record names no TTL at all.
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
    provider: &str,
    older_than: Duration,
    now: DateTime<Utc>,
) -> HostedReapReport {
    let Some(files) = walk_hosted_records(paths, provider) else {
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

/// One hosted Modal sandbox this machine holds a record for, as a read surface
/// reports it.
///
/// Deliberately not a [`HostedReapPlan`]: a listing selects nothing and applies
/// no floor, so it has no `selected` and no `--older-than` to report, and
/// saying "expired" about a record it would not have reaped would be a lie a
/// reader cannot check.
#[derive(Clone, Debug, Serialize)]
pub struct HostedSandboxRow {
    pub launch_id: String,
    /// `None` for a reservation whose `Sandbox.create` never returned an id.
    pub sandbox_id: Option<String>,
    pub sandbox_name: Option<String>,
    pub workspace_id: Option<String>,
    pub environment: Option<String>,
    /// The expiry the record names, recorded or derived from
    /// `launched_at + ttl_seconds`. `None` when it names no readable expiry.
    pub expires_at: Option<DateTime<Utc>>,
    /// What the record's own expiry says about it, against `now`: `live`,
    /// `expired`, `undated` when no expiry could be read or derived, and
    /// `unreadable` when the record could not be decoded at all. A record with
    /// no readable expiry is `undated` whatever its `launched_at` says, because
    /// a listing has no floor to judge one against.
    pub state: &'static str,
    /// Whether this launch ever proved a sandbox id.
    pub proven: bool,
}

/// Every hosted Modal sandbox recorded on this machine, classified against each
/// record's own expiry.
///
/// A pure read: it opens records and nothing else, so no Modal control-plane
/// call is made and no state is touched. `None` — never an empty list — when
/// the state tree could not be enumerated, because an unreadable directory is
/// not a machine with no sandboxes on it.
pub fn list_hosted_sandboxes(
    paths: &RepoboxPaths,
    provider: &str,
    now: DateTime<Utc>,
) -> Option<Vec<HostedSandboxRow>> {
    let mut rows = walk_hosted_records(paths, provider)?
        .into_iter()
        // `state` is read off the expiry the classification resolved, never off
        // the floor branch it took. A listing applies no floor, and the floor
        // branch's own verdict depends on the clock: a record with no expiry
        // and a `launched_at` in the future — which a clock that moved backward
        // produces — classifies `Live` at any floor, and reporting that as
        // `live` would claim a TTL nothing on disk can name. The floor passed
        // in is therefore arbitrary and its result unused.
        .map(|file| {
            let plan = classify(&file.launch_id, file.path, Duration::zero(), now);
            HostedSandboxRow {
                state: match plan.reason {
                    HostedReapSelection::Unreadable => "unreadable",
                    _ if plan.expires_at.is_none() => "undated",
                    HostedReapSelection::Expired => "expired",
                    _ => "live",
                },
                launch_id: plan.launch_id,
                sandbox_id: plan.sandbox_id,
                sandbox_name: plan.sandbox_name,
                workspace_id: plan.workspace_id,
                environment: plan.environment,
                expires_at: plan.expires_at,
                proven: plan.proven,
            }
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| left.launch_id.cmp(&right.launch_id));
    Some(rows)
}

/// The driver's hooks into the reap loop.
///
/// A reap terminates billed sandboxes and deletes the only local record of
/// them, so the pass cannot batch its reporting: an operator who interrupts it
/// — or a process the OS kills mid-loop — must still be left with a stream that
/// names every sandbox this pass already touched. [`observed`] is therefore
/// called between records, not after all of them, and both hooks can stop the
/// pass so a requested cancellation is not answered with one more terminate.
///
/// [`observed`]: HostedReapObserver::observed
pub trait HostedReapObserver {
    /// Called before a record is touched. `false` stops the pass with that
    /// record untouched.
    fn proceed(&mut self) -> bool;

    /// Called as soon as one record's outcome is known and before the next is
    /// touched. `false` stops the pass.
    fn observed(&mut self, outcome: &HostedReapOutcome) -> bool;
}

/// Execute a plan: terminate what it selected, delete those records, release
/// the locks they named, then sweep the secret bundles they orphaned.
///
/// Never called on a dry run, which is what makes "a dry run touches nothing"
/// a structural property rather than a promise each branch has to keep.
pub async fn reap_hosted_records(
    paths: &RepoboxPaths,
    provider: &str,
    mut report: HostedReapReport,
    observer: &mut dyn HostedReapObserver,
    terminator: &dyn TerminateRecorded,
) -> HostedReapReport {
    let mut reaped = Vec::new();
    let mut notes = Vec::new();
    let selected = report.selected().count();
    let mut unexamined = 0;
    for (position, plan) in report.selected().enumerate() {
        if !observer.proceed() {
            unexamined = selected - position;
            break;
        }
        let outcome = reap_one(paths, plan, terminator).await;
        if let Some(reason) = &outcome.unproven {
            let kept = if outcome.record_deleted {
                ""
            } else {
                "; its record and checkout lock were kept for the next prune"
            };
            notes.push(format!(
                "hosted sandbox `{}` was not proven terminated ({reason}); it may keep billing until its own timeout{kept}",
                plan.sandbox_name.as_deref().unwrap_or(&plan.launch_id)
            ));
        }
        let carry_on = observer.observed(&outcome);
        reaped.push(outcome);
        if !carry_on {
            unexamined = selected - position - 1;
            break;
        }
    }
    if unexamined > 0 {
        notes.push(format!(
            "the reap stopped before finishing; {unexamined} selected record(s) were not examined and may still be billing"
        ));
    }
    report.notes.extend(notes);
    // After the deletions: a bundle is an orphan exactly when no record claims
    // its launch id, so sweeping first would spare the bundles this pass is
    // about to orphan and leave them for the next run.
    report.orphaned_secret_bundles = Some(sweep_orphaned_hosted_secret_files(paths, provider));
    report.reaped = Some(reaped);
    report
}

/// Terminate, delete, and unlock one selected record.
async fn reap_one(
    paths: &RepoboxPaths,
    plan: &HostedReapPlan,
    terminator: &dyn TerminateRecorded,
) -> HostedReapOutcome {
    let termination = terminate_selected(plan, terminator).await;
    // The failure policies differ, and deliberately.
    //
    // A *proven* record names a sandbox id: that id stays a usable handle for
    // the next prune, so a terminate that failed for a control-plane reason
    // (expired token, no network, a refusing sidecar) must not be allowed to
    // erase it. ADR 0001 §9: do not mark a record down without an SDK
    // terminate when `from_id` still exists. The record and its lock stay.
    //
    // An *unproven reservation* names only a sandbox name, and deleting it is
    // defensible on exactly one piece of evidence: the sidecar's recovery
    // ladder ran, `Sandbox.list()` returned a readable inventory that did not
    // contain the name, and `Sandbox.from_name` agreed. Past its own TTL — the
    // timeout `Sandbox.create` was given — Modal has already expired whatever
    // that name referred to, and keeping the record would wedge the checkout
    // lock it holds forever: the deadlock the 2026-08-30 audit reproduced. So a
    // *proven-absent* reservation is deleted, and what could not be proven is
    // reported.
    //
    // Every other failure keeps the record, and the distinction is the whole
    // point. A lookup that errored, an unreadable listing, a terminate that
    // errored, a sidecar that died on a missing `uv` — none of them observed
    // absence, they failed to look. Treating "could not determine" as "not
    // there" would delete the only handle to a sandbox that may still be
    // running and billing, which is the exact orphan this reap is the backstop
    // against, produced by the backstop itself. That is the same principle the
    // Wave-1 orphaned-bundle sweep encodes: a directory it cannot enumerate is
    // *nothing to reap*, never *nothing there*. The record and its lock stay,
    // the per-record report names the code and reason, and the next prune pass
    // retries — an expired record does not stop being expired.
    let keep_record = match &termination.unproven {
        // Terminated, or proved already gone: nothing left to hold on to.
        None => false,
        // A proven record names a sandbox id, and that id stays a usable handle
        // for the next prune. ADR 0001 §9: do not mark a record down without an
        // SDK terminate when `from_id` still exists.
        Some(_) if plan.proven => true,
        Some(_) => !termination.proves_absence,
    };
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
///
/// Shared with the failed-launch release in each provider's runtime so the two
/// can never disagree about what a release token means, and so neither can
/// drift into releasing "whatever this environment holds now" — a lock a
/// replacement launch acquired is `superseded`, not this record's to remove.
pub fn release_recorded_lock(paths: &RepoboxPaths, reference: Option<&CheckoutLockRef>) -> String {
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
    /// Whether the failure behind `unproven` is positive evidence that the
    /// sandbox is *gone*, rather than evidence that its fate is unknown. Only a
    /// recovery ladder that ran to completion against a readable inventory
    /// earns this; see [`TerminateFailure::proves_absence`].
    proves_absence: bool,
}

async fn terminate_selected(
    plan: &HostedReapPlan,
    terminator: &dyn TerminateRecorded,
) -> Termination {
    if plan.sandbox_id.is_none() && plan.sandbox_name.is_none() {
        return Termination {
            sandbox_id: None,
            already_gone: false,
            unproven: Some("the record named neither a sandbox id nor a sandbox name".to_owned()),
            // Nothing on the provider's side is ever going to change this answer: the
            // record names nothing to look up, so keeping it would wedge its
            // checkout on a lookup that can never be run. That makes it the one
            // record deletable without a control-plane answer, because no
            // control-plane question exists to ask.
            proves_absence: true,
        };
    }
    match terminator.terminate(&terminate_request(plan)).await {
        // The proven id, not the recorded one: for a reservation the record
        // never held an id, and the one its name resolved to is the only
        // evidence this reap will ever have that the sandbox existed.
        Ok(proof) => Termination {
            sandbox_id: Some(proof.sandbox_id),
            already_gone: proof.already_gone,
            unproven: None,
            proves_absence: false,
        },
        Err(failure) => Termination {
            sandbox_id: plan.sandbox_id.clone(),
            already_gone: false,
            proves_absence: failure.proves_absence(),
            unproven: Some(failure.reason),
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
    let launched_at = timestamp(&body, "launched_at");
    // `expires_at` and `ttl_seconds` are written together and describe the same
    // timeout `Sandbox.create` was given, so a record whose `expires_at` is
    // missing or unparseable can still name its own expiry. Deriving it is what
    // keeps "`--older-than` never shortens a TTL this machine can read" true
    // for exactly the records the lenient decode exists to tolerate: without
    // this, one mangled timestamp would drop a launch created seconds ago onto
    // the floor, and `--older-than 0h` would end it.
    // A record that wrote `ttl_minutes: 0` handed its control plane a
    // *disabled* wall-clock TTL, so there is no expiry to read and the
    // `expires_at` the reservation stamped describes nothing. Reading it
    // anyway would put a long-lived sandbox on the floor six hours after it
    // was created and reap a worktree somebody is still using. Provider-
    // neutral on purpose: the rule is "a disabled TTL has no expiry", not
    // "Daytona is special".
    let ttl_disabled = body.get("ttl_minutes").and_then(serde_json::Value::as_i64) == Some(0);
    let expires_at = if ttl_disabled {
        None
    } else {
        timestamp(&body, "expires_at").or_else(|| expiry_from_ttl(&body, launched_at))
    };
    let reason = if let Some(expires_at) = expires_at {
        // The record's own TTL governs, alone. `--older-than` is not consulted:
        // it must never be able to shorten a live launch's TTL.
        if now >= expires_at {
            HostedReapSelection::Expired
        } else {
            HostedReapSelection::Live
        }
    } else if let Some(launched_at) = launched_at {
        // The record names a launch time but no TTL at all, so nothing on disk
        // can say whether it is live. The floor is the only rule left.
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

/// The expiry a record's `launched_at + ttl_seconds` names, when it names one.
///
/// The fallback for a record whose `expires_at` could not be read. A negative
/// or absurd `ttl_seconds` names no expiry rather than an arbitrary one: an
/// overflow here would otherwise decide a live sandbox's fate.
fn expiry_from_ttl(
    body: &serde_json::Value,
    launched_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let seconds = body
        .get("ttl_seconds")
        .and_then(serde_json::Value::as_i64)
        .filter(|seconds| *seconds >= 0)?;
    launched_at?.checked_add_signed(Duration::try_seconds(seconds)?)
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
    use super::{
        HostedReapReport, HostedReapSelection, TerminateFailure, TerminateProof, TerminateRecorded,
        release_recorded_lock, terminate_request,
    };
    use crate::lock::{CheckoutLock, CheckoutLockRef};
    use crate::record::{HostedRecord, write_hosted_record};
    use chrono::{DateTime, Duration, Utc};
    use repobox_core::paths::RepoboxPaths;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use uuid::Uuid;

    /// The provider these fixtures record under. The reap's policy is
    /// provider-neutral; the records still have to live in one directory.
    const PROVIDER: &str = "modal";

    /// A terminator no fixture here may reach: every record these tests seed
    /// names neither a sandbox id nor a sandbox name, so `terminate_selected`
    /// short-circuits before any provider is asked. Panicking is the assertion
    /// that the short-circuit still holds.
    struct UnreachableTerminator;

    #[async_trait::async_trait]
    impl TerminateRecorded for UnreachableTerminator {
        async fn terminate(
            &self,
            _request: &serde_json::Value,
        ) -> std::result::Result<TerminateProof, TerminateFailure> {
            panic!("these fixtures must never reach a provider");
        }
    }

    fn plan_hosted_reap(
        paths: &RepoboxPaths,
        older_than: Duration,
        now: DateTime<Utc>,
    ) -> HostedReapReport {
        super::plan_hosted_reap(paths, PROVIDER, older_than, now)
    }

    fn list_hosted_sandboxes(
        paths: &RepoboxPaths,
        now: DateTime<Utc>,
    ) -> Option<Vec<super::HostedSandboxRow>> {
        super::list_hosted_sandboxes(paths, PROVIDER, now)
    }

    fn record_path(
        paths: &RepoboxPaths,
        workspace_id: Uuid,
        environment: &str,
        launch_id: &str,
    ) -> PathBuf {
        crate::record::record_path(paths, PROVIDER, workspace_id, environment, launch_id)
    }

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
        let mut record = HostedRecord::reservation_for(
            PROVIDER,
            format!("rbx-{launch_id}"),
            workspace(),
            ENVIRONMENT,
        );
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

    /// A listing selects nothing and applies no floor, so a record that names
    /// no readable expiry is `undated` at every `--older-than` a prune could
    /// have been given — never `expired`, which would invite a reader to
    /// believe a reap would end it.
    #[test]
    fn a_listing_classifies_by_each_record_s_own_expiry_and_never_by_a_floor() {
        let temp = tempfile::tempdir().unwrap();
        let paths = paths(temp.path());
        seed_record(&paths, "live", Duration::hours(5));
        seed_record(&paths, "expired", -Duration::hours(1));
        seed_raw(
            &paths,
            "undated",
            br#"{"sandbox_name":"rbx-undated","launched_at":"2020-01-01T00:00:00Z"}"#,
        );
        seed_raw(&paths, "unreadable", b"{not json");

        let before = state_tree(temp.path());
        let listed = list_hosted_sandboxes(&paths, Utc::now())
            .expect("an enumerable tree lists")
            .into_iter()
            .map(|row| (row.launch_id, row.state, row.proven))
            .collect::<Vec<_>>();
        assert_eq!(
            before,
            state_tree(temp.path()),
            "a listing must not change one byte of state"
        );

        assert_eq!(
            listed,
            vec![
                ("expired".to_owned(), "expired", true),
                ("live".to_owned(), "live", true),
                ("undated".to_owned(), "undated", false),
                ("unreadable".to_owned(), "unreadable", false),
            ],
            "sorted by launch id, classified by each record's own expiry"
        );
    }

    /// A clock that moved backward leaves an expiry-less record with a
    /// `launched_at` in the future, which the reap's floor branch classifies
    /// `Live` at every floor. A listing has no floor, so it must not read that
    /// verdict as a TTL: a record naming no expiry is `undated`, whatever its
    /// launch time says.
    #[test]
    fn a_record_with_no_readable_expiry_is_undated_even_with_a_future_launch_time() {
        let temp = tempfile::tempdir().unwrap();
        let paths = paths(temp.path());
        let ahead = (Utc::now() + Duration::hours(4)).to_rfc3339();
        seed_raw(
            &paths,
            "rolled-back",
            format!(r#"{{"sandbox_name":"rbx-rolled-back","launched_at":"{ahead}"}}"#).as_bytes(),
        );

        let listed = list_hosted_sandboxes(&paths, Utc::now()).expect("an enumerable tree lists");
        assert_eq!(listed[0].state, "undated");
        assert!(listed[0].expires_at.is_none());
        assert_eq!(
            plan_reasons(&paths, Duration::zero())["rolled-back"],
            HostedReapSelection::Live,
            "the reap's own floor verdict is unchanged; only the listing refuses to read it"
        );
    }

    /// An unreadable state tree is *nothing to say*, never *nothing there*: the
    /// teardown proof reads this listing to conclude a sandbox is gone.
    #[test]
    fn an_unenumerable_state_tree_lists_null_rather_than_an_empty_list() {
        let temp = tempfile::tempdir().unwrap();
        let paths = paths(temp.path());
        fs::create_dir_all(paths.state_dir.join("workspaces")).unwrap();
        let mut permissions = fs::metadata(paths.state_dir.join("workspaces"))
            .unwrap()
            .permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            permissions.set_mode(0o000);
            fs::set_permissions(paths.state_dir.join("workspaces"), permissions.clone()).unwrap();
            let listed = list_hosted_sandboxes(&paths, Utc::now());
            permissions.set_mode(0o755);
            fs::set_permissions(paths.state_dir.join("workspaces"), permissions).unwrap();
            assert!(
                listed.is_none(),
                "an unreadable tree must not be reported as a clean machine"
            );
        }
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

    /// The lenient decode's own hazard, closed: a record whose `expires_at`
    /// cannot be read still names its TTL through `launched_at + ttl_seconds`,
    /// so a mangled timestamp cannot drop a seconds-old launch onto the floor
    /// where `--older-than 0h` would end it.
    #[test]
    fn an_unreadable_expiry_falls_back_to_launched_at_plus_ttl_seconds() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let just_now = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        let long_ago = (Utc::now() - Duration::hours(9)).to_rfc3339();
        // Mangled beyond parsing, exactly as a newer or corrupted writer might
        // leave it — the shape the lenient decode exists to tolerate.
        seed_raw(
            &paths,
            "mangled-but-fresh",
            format!(
                r#"{{"sandbox_id":"sb-1","launched_at":"{just_now}","expires_at":"2026-13-45T99:99:99Z","ttl_seconds":21600}}"#
            )
            .as_bytes(),
        );
        // No `expires_at` key at all, and its derived TTL has passed.
        seed_raw(
            &paths,
            "absent-and-stale",
            format!(r#"{{"sandbox_id":"sb-2","launched_at":"{long_ago}","ttl_seconds":21600}}"#)
                .as_bytes(),
        );
        // A TTL that names no duration must not be invented into one.
        seed_raw(
            &paths,
            "negative-ttl",
            format!(r#"{{"sandbox_id":"sb-3","launched_at":"{just_now}","ttl_seconds":-1}}"#)
                .as_bytes(),
        );

        let reasons = plan_reasons(&paths, Duration::zero());
        assert_eq!(
            reasons.get("mangled-but-fresh"),
            Some(&HostedReapSelection::Live),
            "a launch one second old must survive `--older-than 0h` on its recorded TTL"
        );
        assert_eq!(
            reasons.get("absent-and-stale"),
            Some(&HostedReapSelection::Expired),
            "a derived expiry that has passed condemns the record on its own terms, not the floor's"
        );
        assert_eq!(
            reasons.get("negative-ttl"),
            Some(&HostedReapSelection::ExpiredByFloor),
            "an unusable `ttl_seconds` names no expiry, so the floor is all that is left"
        );

        let planned = plan_hosted_reap(&paths, Duration::zero(), Utc::now())
            .planned
            .expect("tree");
        let derived = planned
            .iter()
            .find(|plan| plan.launch_id == "mangled-but-fresh")
            .expect("the fresh record is classified");
        assert!(
            derived.expires_at.is_some(),
            "the reported expiry is the one the classification used, derived or recorded"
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
        let mut record = HostedRecord::reservation_for(PROVIDER, "rbx-x", workspace(), ENVIRONMENT);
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

    /// Records the reap can finish without a sidecar: naming neither a sandbox
    /// id nor a sandbox name, `terminate_selected` short-circuits before any
    /// process is spawned, which is what lets the loop's control flow be tested
    /// on its own.
    fn seed_sidecar_free(paths: &RepoboxPaths, launch_id: &str) -> PathBuf {
        let launched_at = (Utc::now() - Duration::hours(9)).to_rfc3339();
        let expires_at = (Utc::now() - Duration::hours(3)).to_rfc3339();
        seed_raw(
            paths,
            launch_id,
            format!(r#"{{"launched_at":"{launched_at}","expires_at":"{expires_at}"}}"#).as_bytes(),
        )
    }

    /// An observer that answers a fixed script and records what it saw.
    struct ScriptedObserver {
        proceed: bool,
        continue_after: bool,
        seen: Vec<String>,
    }

    impl super::HostedReapObserver for ScriptedObserver {
        fn proceed(&mut self) -> bool {
            self.proceed
        }

        fn observed(&mut self, outcome: &super::HostedReapOutcome) -> bool {
            self.seen.push(outcome.launch_id.clone());
            self.continue_after
        }
    }

    /// A cancellation that lands before the first record leaves every record
    /// where it was, and says how many it never looked at. A backstop that
    /// stopped early must not be readable as one that found nothing to do.
    #[tokio::test]
    async fn a_pass_stopped_before_it_starts_touches_nothing_and_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let first = seed_sidecar_free(&paths, "a-first");
        let second = seed_sidecar_free(&paths, "b-second");

        let mut observer = ScriptedObserver {
            proceed: false,
            continue_after: true,
            seen: Vec::new(),
        };
        let report = super::reap_hosted_records(
            &paths,
            PROVIDER,
            plan_hosted_reap(&paths, Duration::zero(), Utc::now()),
            &mut observer,
            &UnreachableTerminator,
        )
        .await;

        assert!(observer.seen.is_empty());
        assert_eq!(report.reaped.as_deref().map(<[_]>::len), Some(0));
        assert!(
            first.exists() && second.exists(),
            "no record may be touched"
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("2 selected record(s) were not examined")),
            "an interrupted pass must report what it never examined: {:?}",
            report.notes
        );
    }

    /// The property an interrupt depends on: each record is reported before the
    /// next one is touched. Stopping after the first outcome must leave exactly
    /// the second record intact — not "both gone, one reported".
    #[tokio::test]
    async fn each_record_is_observed_before_the_next_one_is_touched() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let first = seed_sidecar_free(&paths, "a-first");
        let second = seed_sidecar_free(&paths, "b-second");

        let mut observer = ScriptedObserver {
            proceed: true,
            continue_after: false,
            seen: Vec::new(),
        };
        let report = super::reap_hosted_records(
            &paths,
            PROVIDER,
            plan_hosted_reap(&paths, Duration::zero(), Utc::now()),
            &mut observer,
            &UnreachableTerminator,
        )
        .await;

        assert_eq!(observer.seen, ["a-first"]);
        assert_eq!(report.reaped.as_deref().map(<[_]>::len), Some(1));
        assert!(!first.exists(), "the observed record was reaped");
        assert!(
            second.exists(),
            "the record after the stop must be untouched, not reaped unreported"
        );
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("1 selected record(s) were not examined")),
            "{:?}",
            report.notes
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
