//! Hosted Daytona runtime: one long-lived sandbox per worktree.
//!
//! The shape differs from Modal's in one decision that colours everything
//! else. Modal bakes a checkout into an image and allocates a tunnel per
//! launch, so a launch *is* a sandbox and tearing one down deletes it. Daytona
//! creates a sandbox once per worktree, gives it a hostname that is stable
//! across stop/start because the sandbox id is invariant, and lets it be
//! stopped and resumed with its filesystem intact. So:
//!
//! - `stack up` **creates or resumes**; it does not create a second sandbox
//!   for a worktree that already has one, because that is the billing failure
//!   this whole design exists to avoid.
//! - `stack down` **stops** and leaves the record. Only `stack down --delete`
//!   deletes. This is the inversion of Modal's record handling.
//!
//! PR5 stops at "sandbox started, record written". It does not sync a worktree
//! (PR6), start the supervisor or gate readiness (PR7), exec (PR8), publish a
//! preview URL (PR9) or build a snapshot (PR10).

pub mod boot;
pub mod browser;
pub mod desktop;
pub mod dump;
pub mod exec;
pub mod lifecycle;
pub mod logs;
pub mod preview;
pub mod quota;
pub mod restart;
pub mod sidecar;
pub mod snapshot;
pub mod sync;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};
use uuid::Uuid;

use repobox_runtime_hosted::lock::CheckoutLock;
use repobox_runtime_hosted::ready::Liveness;
use repobox_runtime_hosted::record::{
    self, HostedRecord, delete_hosted_record, list_hosted_records, write_hosted_record,
};
use repobox_runtime_hosted::runtime::{
    HostedExec, HostedRuntime, LogSink, Termination, UnreapedSandbox,
};
use repobox_runtime_hosted::sidecar::StreamSink;

pub use boot::{SupervisorStarted, boot_session_id, supervisor_start};
pub use desktop::{Desktop, DesktopAction, DesktopPortSource};
pub use dump::{DumpFetched, R2_ENV_NAMES, fetch_dump};
pub use exec::HOSTED_EXEC_WORKDIR;
pub use lifecycle::{SandboxPhase, SupervisorStatus, looks_absent};
pub use preview::{
    DEFAULT_EXPIRES_SECONDS, MAX_EXPIRES_SECONDS, MIN_EXPIRES_SECONDS, Preview, PreviewSet,
};
pub use quota::{CapSource, QuotaVerdict, SandboxShape, judge as judge_quota};
pub use restart::{HOSTED_RESTART_SCRIPT, HostedRestart, RestartTarget};
pub use sidecar::API_KEY_ENV;
pub use snapshot::{DEFAULT_SNAPSHOT, SNAPSHOT_ENV};

/// The provider name every record this crate writes carries.
pub const PROVIDER: &str = "daytona";

/// The floor `stack prune` applies to a Daytona record, whatever
/// `--older-than` was passed.
///
/// Not optional garnish. `auto_delete_interval` is disabled, so prune is the
/// **sole** deletion authority for these sandboxes — nothing in the control
/// plane will ever reap one. That makes the floor the only thing standing
/// between an abandoned worktree and an indefinitely-retained sandbox, and it
/// is also the only thing standing between a `--older-than 0h` meant for the
/// Xata half and every long-lived sandbox on the machine. Thirty days, because
/// an archived sandbox is not billed and the financial gradient past day seven
/// is flat, so the cost of waiting is disk and the cost of being wrong is a
/// developer's work.
pub const PRUNE_FLOOR_DAYS: i64 = 30;

/// Classify every Daytona record on this machine against the floor.
///
/// `--older-than` can only ever make the floor *longer*: a record whose TTL is
/// disabled has no expiry to read, so the floor is the single rule deciding
/// it, and letting a caller shorten it would reap a live sandbox.
pub fn plan_hosted_reap(
    paths: &RepoboxPaths,
    older_than: chrono::Duration,
    now: chrono::DateTime<chrono::Utc>,
) -> repobox_runtime_hosted::reap::HostedReapReport {
    let floor = chrono::Duration::try_days(PRUNE_FLOOR_DAYS)
        .expect("thirty days is representable")
        .max(older_than);
    repobox_runtime_hosted::reap::plan_hosted_reap(paths, PROVIDER, floor, now)
}

/// One workspace environment's Daytona sandbox.
pub struct DaytonaRuntime {
    instance: String,
    checkout: PathBuf,
    workspace_id: Uuid,
    environment: String,
    paths: RepoboxPaths,
    /// Whether a sandbox this runtime **creates** opts its previews out of
    /// authentication.
    ///
    /// Only a create reads it. `public` is a create-time parameter and the SDK
    /// has no `set_public`, so a resume cannot change the posture of the
    /// sandbox it resumes and must not pretend to: the record keeps whatever
    /// the create recorded, and `stack url` re-reads the control plane's own
    /// answer rather than either of them.
    public: bool,
}

/// Proof that [`DaytonaRuntime::preflight`] ran and refused nothing.
///
/// Only `preflight` builds one and only [`DaytonaRuntime::launch_or_resume`]
/// consumes one, so a launch cannot skip the credential refusal — and because
/// that refusal is what stops a 401 traceback from standing in for a named
/// error, skipping it is exactly the failure mode worth making impossible.
#[derive(Debug)]
#[must_use = "a preflight is proof for a launch; dropping it wastes the checks"]
pub struct DaytonaPreflight {
    /// `None` when this launch resolved to a *resume*, which starts a sandbox
    /// by its recorded id and names no snapshot. `create_sandbox` resolves one
    /// itself in the rare case the record disappears between the preflight and
    /// the launch, so the create path can never run without one.
    snapshot: Option<String>,
    /// `None` when the organization id could not be resolved, or the usage
    /// overview could not be read. An unreadable quota is a **failure to
    /// look**, and a failure to look never refuses.
    quota: Option<QuotaVerdict>,
}

impl DaytonaPreflight {
    /// The snapshot a create will use, or `None` for a resume.
    pub fn snapshot(&self) -> Option<&str> {
        self.snapshot.as_deref()
    }

    /// The additive `quota` object a plan carries, or JSON `null` with a note
    /// when nothing could be read.
    pub fn quota_json(&self) -> serde_json::Value {
        self.quota
            .as_ref()
            .map_or(serde_json::Value::Null, QuotaVerdict::to_json)
    }
}

/// What one `stack up --runtime daytona` did.
pub struct DaytonaLaunch {
    pub launch_id: String,
    pub record_path: PathBuf,
    pub record: HostedRecord,
    /// `true` when an existing stopped sandbox was resumed rather than created.
    /// The distinction is reported rather than smoothed over: a resume keeps
    /// the filesystem and the hostname, and a create does not.
    pub resumed: bool,
    /// `true` when this launch **created** the sandbox.
    ///
    /// Not the negation of `resumed`, and the boot depends on the difference.
    /// `resumed` is the sidecar's answer to "was it stopped when I got here",
    /// so it is `false` for a create *and* for a sandbox that was already
    /// running — two cases whose filesystems are opposite. Only a created
    /// sandbox has a cold `/tmp`, and only a cold `/tmp` may boot without the
    /// supervisor's teardown.
    pub created: bool,
    /// The snapshot the sandbox was created from, or `None` when this launch
    /// resumed an existing sandbox and never named one.
    pub snapshot: Option<String>,
}

impl DaytonaRuntime {
    pub fn for_workspace(
        checkout: PathBuf,
        workspace_id: Uuid,
        environment: impl Into<String>,
        paths: RepoboxPaths,
    ) -> Self {
        let environment = environment.into();
        Self {
            instance: format!("daytona:{environment}"),
            checkout,
            workspace_id,
            environment,
            paths,
            public: false,
        }
    }

    /// Opt this launch's *new* sandbox out of preview authentication.
    ///
    /// Irreversible, and irreversible in a way worth spelling out at the seam:
    /// there is no `set_public` on `Sandbox`, so a sandbox is made public by
    /// deleting it and creating another one. A resume ignores this.
    #[must_use]
    pub fn with_public(mut self, public: bool) -> Self {
        self.public = public;
        self
    }

    pub fn environment(&self) -> &str {
        &self.environment
    }

    pub fn has_records(&self) -> Result<bool> {
        Ok(!self.records()?.is_empty())
    }

    /// Every Daytona launch record for this workspace and environment, newest
    /// first. The durable fact the read surfaces answer from: the hosted path
    /// never writes `stack/state.json`.
    pub fn records(&self) -> Result<Vec<HostedRecord>> {
        let mut records =
            list_hosted_records(&self.paths, PROVIDER, self.workspace_id, &self.environment)?
                .into_iter()
                .map(|(_, _, record)| record)
                .collect::<Vec<_>>();
        records.sort_by_key(|record| std::cmp::Reverse(record.launched_at));
        Ok(records)
    }

    pub fn latest_record(&self) -> Result<Option<HostedRecord>> {
        Ok(self.records()?.into_iter().next())
    }

    /// Every refusal that must precede reaching the control plane.
    ///
    /// The credential first, and by name: `--runtime daytona` without
    /// `DAYTONA_API_KEY` is an operator who has not finished setting the
    /// runtime up, and answering that with a 401 traceback from inside the SDK
    /// tells them nothing about which variable to export. Then the snapshot,
    /// because resolving it costs one listing and discovering it is absent or
    /// deactivated *inside* `create` costs the launch budget and reports the
    /// control plane's wording instead of a named action.
    pub async fn preflight(&self) -> Result<DaytonaPreflight> {
        Self::require_api_key()?;
        // The snapshot is resolved only when this launch is going to *create*
        // one. A resume starts a sandbox by its recorded id and never names a
        // snapshot, so gating it on one made a long-lived sandbox hostage to the
        // image it happened to be built from: snapshots deactivate after two
        // weeks of disuse (§6), which is well inside the life of a sandbox this
        // design keeps for months, and the operator would be told
        // `hosted_snapshot_inactive` about a snapshot the resume was never
        // going to touch.
        let snapshot = match self.resumable_record()? {
            Some(_) => None,
            None => Some(self.resolve_snapshot().await?),
        };
        // The quota last, because it is the only one of the three that can
        // decline to answer: an unresolvable organization id reports `null`
        // and does not refuse, so a launch never fails for want of a number
        // nobody could read.
        let quota = match self.invoke("quota", &serde_json::json!({})).await {
            Ok(response) => quota::judge(sidecar::payload(&response), SandboxShape::default())?,
            Err(_) => None,
        };
        Ok(DaytonaPreflight { snapshot, quota })
    }

    /// Resolve the configured snapshot, refusing a missing one separately from
    /// a deactivated one. One listing, and it costs the launch budget nothing
    /// compared with discovering the same fact inside `create`.
    async fn resolve_snapshot(&self) -> Result<String> {
        let requested = snapshot::configured_snapshot();
        let response = self
            .invoke(
                "snapshot_resolve",
                &serde_json::json!({ "name": requested, "exact": true }),
            )
            .await?;
        snapshot::resolved_name(&requested, &response)
    }

    /// Refuse before any network call when the credential is not set.
    ///
    /// Public and checked on every verb, not only on launch: `stack status`
    /// and `stack down` dispatch on a record rather than on argv, so they reach
    /// the control plane too, and answering those with an SDK 401 traceback
    /// names no variable and no action.
    pub fn require_api_key() -> Result<()> {
        let present = std::env::var(API_KEY_ENV)
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        if present {
            return Ok(());
        }
        Err(StackErrorCode::DaytonaApiKeyMissing.error(format!(
            "`--runtime daytona` needs {API_KEY_ENV} in the environment that runs repobox; it is never read from a `.env` file in the checkout and never injected into the sandbox"
        )))
    }

    /// Create the worktree's sandbox, or resume the one it already has.
    ///
    /// The record for a resumed sandbox is **updated in place** rather than
    /// replaced: a second record for one sandbox would make `stack down` look
    /// like two teardowns and would let the newer one's deletion orphan the
    /// older one's checkout lock.
    pub async fn launch_or_resume(&self, preflight: DaytonaPreflight) -> Result<DaytonaLaunch> {
        // The lock covers the *resume* as well as the create, and not only the
        // create. Two concurrent `stack up`s that both found no record would
        // each create a sandbox; two that both found the same stopped one would
        // each start it and each rewrite the record. The first is the billing
        // failure, the second loses a hostname set.
        //
        // The record is read *before* the acquire, and not inside it, because
        // its `checkout_lock` is what lets this resume reclaim the lock its own
        // previous launch retained. Under Modal a retained lock is the whole
        // point — a second `stack up` there is a second billed sandbox. Under
        // Daytona the sandbox auto-stops after an idle hour and the second
        // `stack up` is the advertised resume of that same sandbox, so a
        // retained lock would make the resume reachable only by running
        // `stack down` first, purely to unlock. Reading first is also what keeps
        // the reclaim safe: a launch that is still running holds a nonce no
        // resumable record names yet (see `acquire_reclaiming`).
        let resumable = self.resumable_record()?;
        let lock = CheckoutLock::acquire_reclaiming(
            &self.paths,
            &self.checkout,
            &self.environment,
            resumable
                .as_ref()
                .and_then(|(_, _, record)| record.checkout_lock.as_ref()),
        )?;
        let launch = self
            .launch_or_resume_locked(preflight, &lock, resumable)
            .await?;
        // Only a launch that produced a sandbox retains the lock; every `?`
        // above releases it, which is the "release the checkout lock on a
        // failed create" rule.
        lock.retain();
        Ok(launch)
    }

    /// Stage every root into this record's sandbox, and persist what landed.
    ///
    /// The record is written **after** the sync rather than before it, and
    /// only on success, because `synced_commits` is a claim about what the
    /// sandbox holds. Writing it optimistically would make the next boot send
    /// a thin bundle against a prerequisite that never arrived — recoverable,
    /// since the sandbox refuses it and the host rebuilds standalone, but a
    /// 46 MiB recovery for a lie the host told itself.
    ///
    /// A `--dry-run` sync writes nothing at all: it made no sidecar call, so
    /// there is nothing it could honestly record.
    pub async fn sync_worktrees(
        &self,
        record: &mut HostedRecord,
        record_path: &Path,
        roots: &repobox_runtime_hosted::roots::HostedRoots,
        dry_run: bool,
        sink: sync::SyncSink<'_>,
    ) -> Result<sync::SyncReport> {
        Self::require_api_key()?;
        let sandbox_id = sandbox_id_of(record).ok_or_else(|| {
            StackErrorCode::HostedSandboxAbsent.error(format!(
                "the launch record for `{}` names no sandbox id, so there is nothing to sync into",
                record.sandbox_name
            ))
        })?;
        let report = sync::sync_worktrees(
            sync::SyncRequest {
                sandbox_id: &sandbox_id,
                roots,
                paths: &self.paths,
                synced_commits: &record.synced_commits,
                dry_run,
            },
            &sync::SidecarTransport,
            sink,
        )
        .await?;
        if !dry_run {
            record.synced_commits = report.synced_commits.clone();
            write_hosted_record(record_path, record)?;
        }
        Ok(report)
    }

    /// The phase the control plane reports for this record's sandbox.
    ///
    /// A verb that is about to *write* into a sandbox has to know it is
    /// running, and a record cannot answer that: it is written at launch and
    /// the control plane stops a sandbox after an idle hour without telling
    /// anyone. An unrecognised token is refused rather than assumed, because
    /// inventing `running` here is how a sync reports success against a
    /// sandbox that is archived.
    pub async fn sandbox_phase(&self, record: &HostedRecord) -> Result<SandboxPhase> {
        let sandbox_id = sandbox_id_of(record).ok_or_else(|| {
            StackErrorCode::HostedSandboxAbsent.error(format!(
                "the launch record for `{}` names no sandbox id",
                record.sandbox_name
            ))
        })?;
        let response = self
            .invoke("poll", &serde_json::json!({ "sandbox_id": sandbox_id }))
            .await?;
        sidecar::payload(&response)
            .get("repobox_state")
            .and_then(serde_json::Value::as_str)
            .and_then(SandboxPhase::from_token)
            .ok_or_else(|| {
                StackErrorCode::HostedSidecarFailed.error(format!(
                    "Daytona reported a state this build has no arm for while polling sandbox `{}`; nothing was concluded about it",
                    record.sandbox_name
                ))
            })
    }

    /// Whether this checkout holds a hosted launch lock at all.
    pub fn checkout_lock_held(&self) -> bool {
        CheckoutLock::is_held(&self.paths, &self.checkout)
    }

    pub fn checkout_lock_path(&self) -> PathBuf {
        CheckoutLock::path_for(&self.paths, &self.checkout)
    }

    async fn launch_or_resume_locked(
        &self,
        preflight: DaytonaPreflight,
        lock: &CheckoutLock,
        resumable: Option<(String, PathBuf, HostedRecord)>,
    ) -> Result<DaytonaLaunch> {
        if let Some((launch_id, path, mut record)) = resumable {
            // The authoritative posture check, and it happens BEFORE the
            // start. `--public` is create-time, so a resume cannot honour it,
            // and this is the first point that knows a resume is what is
            // happening: the record has been selected under the checkout lock.
            //
            // Placing it after the start — as the first version did — spends a
            // control-plane call and leaves the sandbox RUNNING behind a
            // refusal, with the lock released on the way out. A launch that
            // refuses must cost nothing, and a sandbox nobody asked to be
            // running is exactly the thing this runtime's teardown semantics
            // make hard to notice.
            //
            // Refused rather than applied-and-ignored: the alternative is a
            // sandbox that answers only to a token while the command line that
            // made it said `--public`, which an operator finds out about from
            // a browser rather than from the CLI.
            if self.public && !record.public {
                return Err(public_over_private_sandbox(&record));
            }
            let response = self
                .invoke(
                    "start",
                    &serde_json::json!({
                        "sandbox_id": record.sandbox_id,
                        "ports": lifecycle::STANDARD_PORTS,
                        "timeout_s": 0,
                    }),
                )
                .await?;
            let data = sidecar::payload(&response);
            let phase = data
                .get("repobox_state")
                .and_then(serde_json::Value::as_str)
                .and_then(SandboxPhase::from_token);
            // A resume succeeds on exactly one phase, and every other phase is
            // named rather than passed over. The earlier shape refused only the
            // resumable phases, which meant `failed`, `absent`, `creating` and a
            // phase this build could not parse all fell through, rewrote the
            // record and reported a successful resume — a `stack up` that says
            // it brought a stack back while the sandbox is dead or gone.
            match phase {
                Some(SandboxPhase::Running) => {}
                // The control plane accepted the start and the sandbox is still
                // stopped. Its filesystem and its hostname survive, so this is a
                // resumable state and not a death — which is exactly why it gets
                // its own code rather than a generic sidecar failure: the agent's
                // next move is to retry the resume or to delete deliberately,
                // never to treat the sandbox as gone.
                Some(phase) if phase.is_resumable() => {
                    return Err(StackErrorCode::HostedSandboxStopped.error(format!(
                        "Daytona sandbox `{}` is still {} after a start was accepted; its filesystem and preview hostnames are intact and the launch record was kept",
                        record.sandbox_name,
                        phase.as_str()
                    )));
                }
                // Absence is its own answer: the record names a sandbox the
                // control plane no longer has. The record is kept, because
                // deleting it here would remove the handle `stack prune` needs
                // to release this checkout's lock.
                Some(SandboxPhase::Absent) => {
                    return Err(StackErrorCode::HostedSandboxAbsent.error(format!(
                        "Daytona reports no sandbox under the recorded id for `{}`; the launch record was kept so `repobox stack prune --older-than 0h` can clear it and release this checkout's lock",
                        record.sandbox_name
                    )));
                }
                // `failed`, `creating`, and a token this build has no arm for.
                // One refusal, and it names the phase rather than guessing at
                // the remedy: `creating` clears by retrying, `failed` does not.
                other => {
                    return Err(StackErrorCode::HostedSidecarFailed.error(format!(
                        "Daytona accepted a start for sandbox `{}` and then reported it as `{}` rather than running; the launch record was kept. Re-run `repobox stack up --runtime daytona` if it is still creating, or `repobox stack down --delete` and launch again if it has failed",
                        record.sandbox_name,
                        other.map_or("an unrecognised state", SandboxPhase::as_str)
                    )));
                }
            }
            record.delete_requested = false;
            // Re-stamped on every resume: the lock this launch holds is the one
            // a later `stack prune` releases, and a stale nonce from the launch
            // that created the sandbox would release a lock that is not ours.
            record.checkout_lock = Some(lock.identity());
            apply_preview_hosts(&mut record, data);
            write_hosted_record(&path, &record)?;
            return Ok(DaytonaLaunch {
                launch_id,
                record_path: path,
                record,
                resumed: data
                    .get("resumed")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true),
                created: false,
                snapshot: preflight.snapshot,
            });
        }
        self.create_sandbox(preflight, lock).await
    }

    /// After an ambiguous `create`, ask whether a sandbox carrying this
    /// launch's label exists, and adopt its id into the kept record.
    ///
    /// Best effort, and deliberately silent: this runs while an error is
    /// already on its way to the caller, and that error is the one worth
    /// reporting. A recovery that itself fails must not replace it — the caller
    /// would then be told about a listing instead of about the create that
    /// failed.
    ///
    /// It adopts an id on exactly one answer: the sidecar drained the listing
    /// and found **one** sandbox carrying this `launch_id`. A listing that
    /// could not be read reports `looked: false` and adopts nothing, because a
    /// failure to look is not an observed absence — and its mirror here, a
    /// failure to look is not an observed *presence* either. More than one
    /// match adopts nothing too: pointing `stack down --delete` at an
    /// arbitrary member of that set would delete a sandbox this launch did not
    /// make.
    async fn adopt_orphaned_sandbox(
        &self,
        path: &Path,
        record: &mut HostedRecord,
        launch_id: &str,
    ) {
        let Ok(response) = self
            .invoke("recover", &serde_json::json!({ "launch_id": launch_id }))
            .await
        else {
            return;
        };
        let data = sidecar::payload(&response);
        if data.get("found").and_then(serde_json::Value::as_bool) != Some(true) {
            return;
        }
        let Some(sandbox_id) = data
            .get("sandbox_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        record.sandbox_id = Some(sandbox_id.to_owned());
        if let Some(name) = data
            .get("sandbox_name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
        {
            name.clone_into(&mut record.sandbox_name);
        }
        // A write that fails leaves the record as it was, which is the state
        // this function was called in. Nothing to report and nothing to undo.
        let _ = write_hosted_record(path, record);
    }

    /// The record a `stack up` would resume, if any — the launch's own answer,
    /// exposed so a guard cannot reach a different one.
    ///
    /// `latest_record` is the wrong question for anything that reasons about
    /// what the *next* launch will do: it returns the newest record whether or
    /// not a launch would resume it, and a record with `delete_requested` set
    /// is newest right up until the next pass observes the sandbox gone.
    pub fn resumable_launch_record(&self) -> Result<Option<HostedRecord>> {
        Ok(self.resumable_record()?.map(|(_, _, record)| record))
    }

    /// The record whose sandbox `stack up` resumes, if this environment has one.
    ///
    /// A record with a `delete_requested` sandbox is deliberately **not**
    /// resumable: the control plane has already accepted a delete for it, and
    /// starting it is a race whose winner is unpredictable.
    fn resumable_record(&self) -> Result<Option<(String, PathBuf, HostedRecord)>> {
        let mut candidates =
            list_hosted_records(&self.paths, PROVIDER, self.workspace_id, &self.environment)?
                .into_iter()
                .filter(|(_, _, record)| {
                    !record.delete_requested
                        && record
                            .sandbox_id
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|id| !id.is_empty())
                })
                .collect::<Vec<_>>();
        candidates.sort_by_key(|(_, _, record)| std::cmp::Reverse(record.launched_at));
        Ok(candidates.into_iter().next())
    }

    async fn create_sandbox(
        &self,
        preflight: DaytonaPreflight,
        lock: &CheckoutLock,
    ) -> Result<DaytonaLaunch> {
        // Normally the preflight already resolved it. It carries `None` only
        // when the preflight saw a resumable record that has since gone — a
        // `stack down --delete` racing this launch — so the create resolves one
        // itself rather than inventing a snapshot name or refusing on a state
        // that is perfectly recoverable.
        let snapshot = match preflight.snapshot {
            Some(snapshot) => snapshot,
            None => self.resolve_snapshot().await?,
        };
        let launch_id = Uuid::new_v4().to_string();
        let sandbox_name = format!("rbx-{launch_id}");
        let mut record = HostedRecord::reservation_for(
            PROVIDER,
            &sandbox_name,
            self.workspace_id,
            &self.environment,
        );
        record.ttl_minutes = Some(lifecycle::TTL_MINUTES);
        record.auto_stop_minutes = Some(lifecycle::AUTO_STOP_MINUTES);
        record.auto_archive_minutes = Some(lifecycle::AUTO_ARCHIVE_MINUTES);
        record.auto_delete_minutes = Some(lifecycle::AUTO_DELETE_MINUTES);
        // Stamped on the reservation, before create is called: a launch that
        // dies mid-create leaves the record behind by design, and that record
        // is the only handle a later prune has on the lock this launch holds.
        record.checkout_lock = Some(lock.identity());
        // Stamped on the reservation for the same reason the lock is: if the
        // create half-succeeds, the record left behind has to describe the
        // posture the sandbox was asked for, because nothing can change it
        // afterwards.
        record.public = self.public;
        let path = record::record_path(
            &self.paths,
            PROVIDER,
            self.workspace_id,
            &self.environment,
            &launch_id,
        );
        // The reservation lands before `create` so a launch that dies mid-create
        // still leaves the handle a later teardown needs. Daytona makes that
        // sharper than it was for Modal: auto-delete is disabled, so a sandbox
        // whose record was never written is retained until somebody finds it in
        // the dashboard.
        write_hosted_record(&path, &record)?;
        let reserved = self
            .invoke(
                "reserve",
                &serde_json::json!({
                    "workspace_id": record.workspace_id,
                    "environment": record.environment,
                    "host_id": record.host_id,
                    "launch_id": launch_id,
                }),
            )
            .await;
        let labels = match reserved {
            Ok(response) => sidecar::payload(&response)
                .get("labels")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
            Err(error) => {
                let _ = delete_hosted_record(&path);
                return Err(error);
            }
        };
        let created = self
            .invoke_with_secret_file(
                "create",
                &serde_json::json!({
                    "snapshot": snapshot,
                    "labels": labels,
                    "intervals": lifecycle::create_intervals(),
                    "ephemeral": lifecycle::EPHEMERAL,
                    "public": self.public,
                    "ports": lifecycle::STANDARD_PORTS,
                    "timeout_s": 0,
                }),
                // PR5 launches with no vault bundle: it never boots the supervisor,
                // so there is nothing inside the sandbox to consume one. PR7
                // composes the boot environment and passes it here, and the
                // sidecar's `env_vars` path — deny list included — already carries
                // it.
                None,
            )
            .await;
        let created = match created {
            Ok(created) => created,
            // The record **stays**, for the same reason the missing-`sandbox_id`
            // branch below keeps it. This is not a create that never happened:
            // a timeout, a dropped response or a sidecar that died after the
            // SDK call can all report an error over a sandbox the control plane
            // already made. Daytona sharpens that: `auto_delete_interval` is
            // disabled, so deleting the only local handle leaves a sandbox that
            // is retained, billing, and findable only in the dashboard. Compare
            // `reserve` above, whose error branch does delete the record —
            // `reserve` composes a label set and makes no network call at all,
            // so an error there proves no sandbox exists.
            //
            // But a kept reservation carries no `sandbox_id`, so on its own it
            // is a handle that reaches nothing. One best-effort lookup by the
            // launch label closes that: if the create did make a sandbox, the
            // id is stamped into the record before the original error is
            // returned, and `stack down --delete` can reach it.
            Err(error) => {
                self.adopt_orphaned_sandbox(&path, &mut record, &launch_id)
                    .await;
                return Err(error);
            }
        };
        let data = sidecar::payload(&created);
        let Some(sandbox_id) = data
            .get("sandbox_id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            // The record stays. A create that answered without an id may still
            // have made a sandbox, and deleting the only local trace of it is
            // how a billed sandbox becomes invisible.
            return Err(StackErrorCode::HostedSdkUnavailable
                .error("the Daytona sidecar create did not return a sandbox_id; the launch record was kept so `repobox stack down --delete --force` can reach it"));
        };
        record.sandbox_id = Some(sandbox_id.to_owned());
        if let Some(name) = data
            .get("sandbox_name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
        {
            name.clone_into(&mut record.sandbox_name);
        }
        apply_preview_hosts(&mut record, data);
        // The id is written into the record before the phase is judged, and the
        // record is written whatever the phase turns out to be: a sandbox the
        // control plane made is a sandbox somebody has to be able to delete, and
        // the id is the handle that makes `stack down --delete` possible. Only
        // then is a non-running phase refused — otherwise a `failed` create
        // would report a launch that succeeded, which is the same hole the
        // resume path had.
        write_hosted_record(&path, &record)?;
        let created_phase = data
            .get("repobox_state")
            .and_then(serde_json::Value::as_str)
            .and_then(SandboxPhase::from_token);
        if created_phase != Some(SandboxPhase::Running) {
            return Err(StackErrorCode::HostedSidecarFailed.error(format!(
                "Daytona created sandbox `{}` and reported it as `{}` rather than running; the launch record was written first, so `repobox stack down --delete` can reach it",
                record.sandbox_name,
                created_phase.map_or("an unrecognised state", SandboxPhase::as_str)
            )));
        }
        Ok(DaytonaLaunch {
            launch_id,
            record_path: path,
            record,
            resumed: false,
            created: true,
            snapshot: Some(snapshot),
        })
    }

    /// Stop every recorded sandbox and **keep** the record.
    ///
    /// The inversion of Modal's teardown, and the single most likely place for
    /// a copy-paste bug: a stopped Daytona sandbox keeps its filesystem and its
    /// hostname and is resumed by the next `stack up`, so deleting its record
    /// would strand it — auto-delete is disabled, so nothing else would ever
    /// find it.
    pub async fn stop_records(&self) -> Result<Vec<String>> {
        let mut stopped = Vec::new();
        for (launch_id, path, mut record) in
            list_hosted_records(&self.paths, PROVIDER, self.workspace_id, &self.environment)?
        {
            let Some(sandbox_id) = sandbox_id_of(&record) else {
                continue;
            };
            let response = self
                .invoke(
                    "stop",
                    &serde_json::json!({ "sandbox_id": sandbox_id, "timeout_s": 0 }),
                )
                .await?;
            record.ready_at = None;
            write_hosted_record(&path, &record)?;
            let _ = &response;
            stopped.push(launch_id);
        }
        Ok(stopped)
    }

    /// Delete every recorded sandbox, and delete a record only once its
    /// absence has been **observed**.
    ///
    /// `wait` is the caller's: an interactive `stack down --delete` has a human
    /// in front of it and can afford a bounded wait, so it observes the
    /// absence and clears the record in one pass. The reaper uses `wait=false`
    /// for speed, records `delete_requested` on the record it keeps, and lets
    /// the next pass see the 404. An accepted delete is not an observed
    /// absence, and treating it as one is how a live sandbox loses the record
    /// that is its only handle.
    pub async fn delete_records(&self, wait: bool) -> Result<Termination> {
        let mut deleted = Vec::new();
        let mut unreaped = Vec::new();
        for (launch_id, path, mut record) in
            list_hosted_records(&self.paths, PROVIDER, self.workspace_id, &self.environment)?
        {
            let Some(sandbox_id) = sandbox_id_of(&record) else {
                // A reservation that never learned a sandbox id describes
                // nothing the control plane can be asked about; the record is
                // the whole artifact and deleting it is the entire teardown.
                delete_hosted_record(&path)?;
                deleted.push(launch_id);
                continue;
            };
            let response = self
                .invoke(
                    "delete",
                    &serde_json::json!({ "sandbox_id": sandbox_id, "wait": wait, "timeout_s": 0 }),
                )
                .await?;
            let data = sidecar::payload(&response);
            let observed_absent = data
                .get("observed_absent")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if observed_absent {
                delete_hosted_record(&path)?;
                deleted.push(launch_id);
                continue;
            }
            record.delete_requested = true;
            write_hosted_record(&path, &record)?;
            unreaped.push(UnreapedSandbox {
                launch_id,
                sandbox_id: Some(sandbox_id),
                sandbox_name: record.sandbox_name.clone(),
                reason: "the delete was accepted but the sandbox has not been observed gone; the record is kept until a later pass sees its 404".to_owned(),
            });
        }
        Ok(Termination {
            deleted,
            stopped: Vec::new(),
            unreaped,
        })
    }

    /// Bump the sandbox's last-activity clock.
    ///
    /// Best effort and deliberately infallible: the keepalive protects a
    /// working session from `auto_stop_interval`, and a read surface that
    /// failed to *report* because its keepalive failed would be worse than a
    /// sandbox that stopped an hour early. Its own verb, because an SDK poll
    /// does not count as activity and a keepalive folded into one would
    /// silently depend on whether a status read happened to run.
    pub async fn refresh_activity(&self, record: &HostedRecord) -> bool {
        let Some(sandbox_id) = sandbox_id_of(record) else {
            return false;
        };
        self.invoke_within(
            "activity",
            &serde_json::json!({ "sandbox_id": sandbox_id }),
            sidecar::status_liveness_deadline(),
        )
        .await
        .is_ok()
    }

    /// Every control-plane call goes through one of these three, so the
    /// credential refusal cannot be forgotten at a call site.
    async fn invoke(&self, verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
        Self::require_api_key()?;
        sidecar::invoke(verb, request).await
    }

    async fn invoke_within(
        &self,
        verb: &str,
        request: &serde_json::Value,
        deadline: std::time::Duration,
    ) -> Result<serde_json::Value> {
        Self::require_api_key()?;
        sidecar::invoke_within(verb, request, deadline).await
    }

    async fn invoke_with_secret_file(
        &self,
        verb: &str,
        request: &serde_json::Value,
        secret_file: Option<&std::path::Path>,
    ) -> Result<serde_json::Value> {
        Self::require_api_key()?;
        sidecar::invoke_with_secret_file(verb, request, secret_file).await
    }

    async fn poll_liveness(
        &self,
        record: &HostedRecord,
        deadline: std::time::Duration,
    ) -> Liveness {
        self.poll_liveness_with_axis(record, deadline, false).await
    }

    /// One `poll`, optionally carrying the supervisor axis and the keepalive.
    ///
    /// Both ride the same round trip on purpose. The axis is only meaningful
    /// while a launch is waiting on a boot it started, and the keepalive is
    /// only load-bearing there too: `auto_stop_interval` fires on an idle
    /// sandbox whatever is running inside it, an SDK control-plane call does
    /// not count as activity, and a cold boot that includes a `bun run build`
    /// is a long time to be invisible to the thing that stops you.
    ///
    /// `03-crate-design.md` §7.5 rule 4 asks for the keepalive on a `000`
    /// class specifically. It is unconditional here instead, because the
    /// readiness loop polls liveness at most every 30 s against a 60-minute
    /// window — so the cheaper, class-free rule is already far inside the
    /// margin, and it removes a dependency on which class a probe happened to
    /// return.
    async fn poll_liveness_with_axis(
        &self,
        record: &HostedRecord,
        deadline: std::time::Duration,
        keepalive: bool,
    ) -> Liveness {
        let Some(sandbox_id) = sandbox_id_of(record) else {
            return Liveness::NotChecked;
        };
        match self
            .invoke_within(
                "poll",
                &serde_json::json!({
                    "sandbox_id": sandbox_id,
                    "session_id": record.boot_session_id,
                    "command_id": record.boot_command_id,
                    "keepalive": keepalive,
                }),
                deadline,
            )
            .await
        {
            Ok(response) => liveness_from_poll(sidecar::payload(&response)),
            Err(error) => Liveness::Unknown {
                reason: bounded_reason(&error.message),
            },
        }
    }
}

/// The readiness gate's view of one recorded Daytona sandbox.
///
/// Two axes, one round trip. The sandbox axis answers "is the machine there",
/// which is what Modal's probe answers too; the supervisor axis answers "is
/// the stack on it alive", which Modal has no equivalent for because there the
/// supervisor **is** the sandbox. Keeping them separate is the whole point:
/// nginx binds last, so between those two answers lies every boot that left
/// `:8080` at 502 forever while the control plane reported perfect health.
pub struct RecordedDaytonaLiveness<'a> {
    runtime: &'a DaytonaRuntime,
    record: &'a HostedRecord,
    on_observe: &'a (dyn Fn(&Liveness) + Sync),
}

impl<'a> RecordedDaytonaLiveness<'a> {
    pub fn new(
        runtime: &'a DaytonaRuntime,
        record: &'a HostedRecord,
        on_observe: &'a (dyn Fn(&Liveness) + Sync),
    ) -> Self {
        Self {
            runtime,
            record,
            on_observe,
        }
    }
}

#[async_trait::async_trait]
impl repobox_runtime_hosted::ready::LivenessProbe for RecordedDaytonaLiveness<'_> {
    async fn observe(&self, deadline: std::time::Duration) -> Liveness {
        let liveness = self
            .runtime
            .poll_liveness_with_axis(self.record, deadline, true)
            .await;
        (self.on_observe)(&liveness);
        liveness
    }

    fn sandbox_id(&self) -> Option<&str> {
        self.record
            .sandbox_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }
}

/// `--public` asked for, against a sandbox that already exists and is private.
///
/// One constructor, called from two places on purpose. The launch refuses
/// **inside the checkout lock**, where the record it is about to resume is the
/// record it actually resumes; `stack up` also refuses before the preflight,
/// so the common case costs no control-plane call. The early one is a fast
/// path and never the authority — it reads outside the lock, so between its
/// answer and the launch's another launch can record a resumable sandbox, and
/// a read that merely failed must not be allowed to look like an absence.
/// Only the locked check can be believed, and it is the one that decides.
pub fn public_over_private_sandbox(record: &HostedRecord) -> RepoboxError {
    StackErrorCode::HostedOperationUnsupported
        .error(format!(
            "`--public` cannot be applied to Daytona sandbox `{name}`, which this environment already has and which was created private: `public` is a create-time parameter and the SDK has no `set_public`, so a resume cannot change it",
            name = record.sandbox_name,
        ))
        .with_suggestion(
            "Run `repobox stack up --runtime daytona` without `--public` to resume the private sandbox, or `repobox stack down --delete` and launch again with `--public` — which discards that sandbox's synced worktrees, its built frontend and its hostname.",
        )
}

/// The non-empty recorded sandbox id, if this record describes a sandbox.
pub(crate) fn sandbox_id_of(record: &HostedRecord) -> Option<String> {
    record
        .sandbox_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// Copy the hostnames a create or start reported onto the record.
///
/// Only `https` origins survive, and the preview **token** the same call
/// carries is deliberately not stored anywhere: it rotates on every stop/start
/// and it authenticates the web terminal, so a persisted copy is both stale and
/// shell access.
fn apply_preview_hosts(record: &mut HostedRecord, data: &serde_json::Value) {
    record.ports = lifecycle::STANDARD_PORTS.to_vec();
    // The control plane's answer wins over the launch flag whenever it gives
    // one: `public` is immutable after create, so a record that disagreed with
    // the sandbox would be a posture nobody could correct.
    if let Some(public) = data.get("public").and_then(serde_json::Value::as_bool) {
        record.public = public;
    }
    let Some(hosts) = data
        .get("preview_hosts")
        .and_then(serde_json::Value::as_object)
    else {
        return;
    };
    for (port, url) in hosts {
        if let Some(url) = url
            .as_str()
            .map(str::trim)
            .filter(|url| url.starts_with("https://"))
        {
            record.preview_hosts.insert(
                port.clone(),
                url.split(['?', '#']).next().unwrap_or(url).to_owned(),
            );
        }
    }
}

/// Read a `poll` response as a liveness verdict.
///
/// `repobox_state` is the discriminator and it is required: a response that
/// omits it proves nothing, and defaulting either way invents a life or a
/// death. A `stopped` or `archived` sandbox is **not** dead — its filesystem
/// and hostname survive and `stack up` resumes it — so it reports `Exited`
/// without an exit code rather than `Running`, and the surfaces that must say
/// so use `hosted_sandbox_stopped`.
fn liveness_from_poll(data: &serde_json::Value) -> Liveness {
    let Some(phase) = data
        .get("repobox_state")
        .and_then(serde_json::Value::as_str)
        .and_then(SandboxPhase::from_token)
    else {
        return Liveness::Unknown {
            reason: "the Daytona sidecar poll reported no state".to_owned(),
        };
    };
    match phase {
        SandboxPhase::Running | SandboxPhase::Creating => supervisor_liveness(data),
        SandboxPhase::Absent
        | SandboxPhase::Stopped
        | SandboxPhase::Archived
        | SandboxPhase::Failed => Liveness::Exited { exit_code: None },
    }
}

/// The supervisor axis of a running sandbox, or `Running` when there is none.
///
/// Read only for a sandbox the control plane calls alive, because that is the
/// only case where the two can disagree — and it is the interesting one. The
/// sidecar reports `not_started` when the launch passed no session, `running`
/// while `exit_code` is null, `exited` with the code, and `unknown` whenever
/// the read itself failed.
///
/// `unknown` is **not** a death and never becomes one: reporting a failure to
/// read as a clean exit would abandon healthy boots, which is the mirror of
/// the bug the axis exists to fix. It is `Running` here, and a supervisor that
/// really has died is caught by the next poll.
fn supervisor_liveness(data: &serde_json::Value) -> Liveness {
    let Some(axis) = data.get("supervisor") else {
        return Liveness::Running;
    };
    if axis.get("status").and_then(serde_json::Value::as_str) != Some("exited") {
        return Liveness::Running;
    }
    Liveness::SupervisorExited {
        exit_code: axis.get("exit_code").and_then(serde_json::Value::as_i64),
    }
}

/// Keep a nested failure reason short enough to stay readable inside an error
/// envelope. The input is already secret-redacted by the sidecar layer.
fn bounded_reason(reason: &str) -> String {
    const LIMIT: usize = 240;
    let collapsed = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= LIMIT {
        return collapsed;
    }
    let kept = collapsed.chars().take(LIMIT).collect::<String>();
    format!("{kept}…")
}

/// Daytona's half of the runtime-selection seam.
///
/// `terminate_records` is where the stop-versus-delete inversion lands: for
/// Modal it deletes the sandbox and the record, and here it **stops** the
/// sandbox and keeps the record, because the record is how the next `stack up`
/// finds the sandbox to resume.
#[async_trait(?Send)]
impl HostedRuntime for DaytonaRuntime {
    fn provider(&self) -> &'static str {
        PROVIDER
    }

    fn records(&self) -> Result<Vec<HostedRecord>> {
        Self::records(self)
    }

    async fn terminate_records(&self, force: bool) -> Result<Termination> {
        match self.stop_records().await {
            // `deleted` stays empty and `stopped` carries the launch ids:
            // `stack down` stopped these sandboxes and their records are still
            // on disk for the next launch to resume, so reporting them as
            // deleted would tell an agent its only handle is gone. Dropping
            // them entirely — which this did — was the other failure: a
            // teardown that stopped three sandboxes reported nothing at all,
            // and `stack down` printed "no launch record remained to
            // terminate".
            Ok(stopped) => Ok(Termination {
                deleted: Vec::new(),
                stopped,
                unreaped: Vec::new(),
            }),
            // The launch id is read from the record file's own name, exactly
            // as the stop path reads it. It used to be `String::new()`, so
            // every `hosted_sandbox_unreaped` event `--force` emitted keyed on
            // `""` — and a caller joining those events by launch id collapsed
            // every unreaped sandbox onto one row.
            Err(error) if force => Ok(Termination {
                deleted: Vec::new(),
                stopped: Vec::new(),
                unreaped: list_hosted_records(
                    &self.paths,
                    PROVIDER,
                    self.workspace_id,
                    &self.environment,
                )?
                .into_iter()
                .map(|(launch_id, _, record)| UnreapedSandbox {
                    launch_id,
                    sandbox_id: record.sandbox_id.clone(),
                    sandbox_name: record.sandbox_name,
                    reason: bounded_reason(&error.message),
                })
                .collect(),
            }),
            Err(error) => Err(error),
        }
    }

    async fn observe_sandbox_liveness_for_status(&self, record: &HostedRecord) -> Liveness {
        // The keepalive rides on the read, and it is a separate call rather
        // than a flag on the poll: a plain SDK control-plane call does not
        // count as activity, so `stack status` would otherwise watch a sandbox
        // idle its way to a stop while reporting it healthy every minute.
        self.refresh_activity(record).await;
        self.poll_liveness(record, sidecar::status_liveness_deadline())
            .await
    }

    async fn stream_hosted_logs<'a>(
        &'a self,
        record: &'a HostedRecord,
        source: &'a str,
        tail: usize,
        follow: bool,
        interrupt: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>,
        on_line: LogSink<'a>,
    ) -> Result<repobox_runtime_hosted::logs::HostedLogOutcome> {
        self.stream_log_source(record, source, tail, follow, interrupt, on_line)
            .await
    }

    async fn exec<'a>(
        &'a self,
        record: &'a HostedRecord,
        sandbox_id: &'a str,
        argv: &'a [String],
        sink: StreamSink<'a>,
    ) -> Result<HostedExec> {
        self.exec_in_sandbox(record, sandbox_id, argv, sink).await
    }
}

#[async_trait]
impl repobox_core::runtime::RuntimeDriver for DaytonaRuntime {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    fn instance(&self) -> &str {
        &self.instance
    }

    async fn detect(
        &self,
        _repository: &std::path::Path,
    ) -> Result<repobox_core::runtime::RuntimeDetection> {
        Ok(repobox_core::runtime::RuntimeDetection {
            driver: self.name().to_owned(),
            ..repobox_core::runtime::RuntimeDetection::default()
        })
    }

    async fn status(&self) -> Result<repobox_core::runtime::RuntimeStatus> {
        Ok(repobox_core::runtime::RuntimeStatus {
            running: self.has_records()?,
            services: Vec::new(),
        })
    }

    async fn start(
        &self,
        _environment: &std::collections::BTreeMap<String, String>,
        _detach: bool,
    ) -> Result<()> {
        let preflight = self.preflight().await?;
        self.launch_or_resume(preflight).await.map(|_| ())
    }

    async fn stop(&self) -> Result<()> {
        self.stop_records().await.map(|_| ())
    }

    /// Stop and start *is* the restart, and it is spelled as two commands.
    ///
    /// Unlike Modal, a Daytona restart is genuinely possible — the sandbox
    /// survives it with the same id and the same hostname. It is still refused
    /// here, because what a caller means by "restart" is almost always the
    /// stack inside the sandbox rather than the sandbox, and silently cycling
    /// the sandbox would lose every process without saying so.
    async fn restart(&self, _service: Option<&str>) -> Result<()> {
        Err(StackErrorCode::HostedRestartUnsupported.error(
            "a Daytona sandbox has no in-place restart of the stack inside it; run `repobox stack down` and then `repobox stack up --runtime daytona`, which resumes the same sandbox with the same hostname",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &std::path::Path) -> RepoboxPaths {
        RepoboxPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        }
    }

    fn runtime(root: &std::path::Path) -> DaytonaRuntime {
        DaytonaRuntime::for_workspace(
            root.join("checkout"),
            Uuid::nil(),
            "feature/daytona",
            paths(root),
        )
    }

    /// The credential is refused by name, before anything reaches the network.
    /// An SDK 401 traceback names no variable and no action.
    #[test]
    fn a_missing_api_key_is_refused_by_name() {
        // SAFETY-free: `std::env::remove_var` is unsafe in edition 2024, so the
        // check is driven through the same reader with the variable absent.
        let error = match std::env::var(API_KEY_ENV) {
            Ok(value) if !value.trim().is_empty() => return,
            _ => DaytonaRuntime::require_api_key().expect_err("an absent key must refuse"),
        };
        assert_eq!(error.code, StackErrorCode::DaytonaApiKeyMissing.code());
        assert!(
            error.message.contains(API_KEY_ENV) && error.message.contains(".env"),
            "the refusal must name the variable and say it is not read from a checkout: {}",
            error.message
        );
    }

    /// A `stopped` sandbox is not a dead one, but it is not running either, and
    /// a response that reports no state at all is neither.
    #[test]
    fn a_poll_without_a_state_is_unknown_and_stopped_is_not_running() {
        assert_eq!(
            liveness_from_poll(&serde_json::json!({"repobox_state": "running"})),
            Liveness::Running
        );
        assert_eq!(
            liveness_from_poll(&serde_json::json!({"repobox_state": "stopped"})),
            Liveness::Exited { exit_code: None }
        );
        assert_eq!(
            liveness_from_poll(&serde_json::json!({"repobox_state": "archived"})),
            Liveness::Exited { exit_code: None }
        );
        for malformed in [
            serde_json::json!({}),
            serde_json::json!({"repobox_state": "paused"}),
            serde_json::json!({"repobox_state": null}),
        ] {
            assert!(
                matches!(liveness_from_poll(&malformed), Liveness::Unknown { .. }),
                "{malformed} must not become a verdict"
            );
        }
    }

    /// Only https origins reach the record, the query is stripped, and no token
    /// field exists to receive one.
    #[test]
    fn preview_hosts_are_https_and_query_free_and_carry_no_token() {
        let mut record =
            HostedRecord::reservation_for(PROVIDER, "rbx-1", Uuid::nil(), "feature/daytona");
        apply_preview_hosts(
            &mut record,
            &serde_json::json!({
                "preview_hosts": {
                    "8080": "https://8080-sb-1.daytonaproxy01.net?token=leak",
                    "9000": "https://9000-sb-1.daytonaproxy01.net",
                    "6080": "http://insecure.example"
                }
            }),
        );
        assert_eq!(
            record.preview_hosts.get("8080").map(String::as_str),
            Some("https://8080-sb-1.daytonaproxy01.net")
        );
        assert_eq!(
            record.preview_hosts.get("9000").map(String::as_str),
            Some("https://9000-sb-1.daytonaproxy01.net")
        );
        assert!(!record.preview_hosts.contains_key("6080"));
        assert_eq!(record.ports, vec![8080, 9000]);
        let encoded = serde_json::to_value(&record).expect("encode");
        assert!(
            encoded.get("preview_token").is_none(),
            "the standard preview token rotates on every stop/start and must never be persisted"
        );
    }

    /// A record whose delete was accepted is not resumed: the control plane is
    /// already taking it away and starting it is a race.
    #[test]
    fn a_record_with_an_accepted_delete_is_not_resumable() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime(directory.path());
        let mut record =
            HostedRecord::reservation_for(PROVIDER, "rbx-1", Uuid::nil(), "feature/daytona");
        record.sandbox_id = Some("sb-1".to_owned());
        record.delete_requested = true;
        write_hosted_record(
            &record::record_path(
                &runtime.paths,
                PROVIDER,
                Uuid::nil(),
                "feature/daytona",
                "launch-1",
            ),
            &record,
        )
        .expect("seed");

        assert!(runtime.resumable_record().unwrap().is_none());
        assert_eq!(runtime.records().unwrap().len(), 1, "the record is kept");
    }

    /// A reservation with no sandbox id is not resumable either — there is
    /// nothing to start — and it is still listed, because it may describe a
    /// sandbox whose id was never returned.
    #[test]
    fn a_reservation_without_a_sandbox_id_is_not_resumed_but_stays_visible() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = runtime(directory.path());
        let record =
            HostedRecord::reservation_for(PROVIDER, "rbx-1", Uuid::nil(), "feature/daytona");
        write_hosted_record(
            &record::record_path(
                &runtime.paths,
                PROVIDER,
                Uuid::nil(),
                "feature/daytona",
                "launch-1",
            ),
            &record,
        )
        .expect("seed");

        assert!(runtime.resumable_record().unwrap().is_none());
        assert!(runtime.has_records().unwrap());
    }

    /// The refusal both posture checks raise, so they cannot drift apart.
    ///
    /// The locked one in `launch_or_resume_locked` is the authority and the
    /// one in `stack.rs` is a fast path that reads outside the lock; two
    /// hand-written copies of this message would be two answers waiting to
    /// disagree about what `--public` means.
    #[test]
    fn the_public_posture_refusal_names_the_sandbox_and_both_ways_out() {
        let mut record =
            HostedRecord::reservation_for(PROVIDER, "sb-private", Uuid::nil(), "feature/daytona");
        record.sandbox_id = Some("sb-private".to_owned());
        let error = public_over_private_sandbox(&record);
        assert_eq!(error.code, "hosted_operation_unsupported");
        assert_eq!(error.kind.exit_code(), 2);
        assert!(error.message.contains("sb-private"), "{}", error.message);
        assert!(
            error.message.contains("create-time"),
            "the refusal must say WHY it cannot be applied: {}",
            error.message
        );
        let suggestion = error.suggestion.as_deref().expect("a way out");
        // Both routes, and what the destructive one costs.
        assert!(suggestion.contains("without `--public`"), "{suggestion}");
        assert!(suggestion.contains("stack down --delete"), "{suggestion}");
        assert!(suggestion.contains("discards"), "{suggestion}");
    }

    #[test]
    fn bounded_reason_collapses_whitespace_and_caps_the_tail() {
        assert_eq!(bounded_reason("a\n  b\tc"), "a b c");
        assert!(bounded_reason(&"x".repeat(400)).ends_with('…'));
    }

    /// The axis is only read for a sandbox the control plane calls alive,
    /// because that is the only case where the two answers can disagree — and
    /// it is the one that matters: nginx binds last, so between "sandbox
    /// running" and "supervisor running" lies every boot that leaves `:8080`
    /// at 502 forever.
    #[test]
    fn a_running_sandbox_reports_its_supervisor_and_a_dead_one_reports_itself() {
        let poll = |state: &str, supervisor: serde_json::Value| {
            let mut data = serde_json::json!({ "repobox_state": state });
            if !supervisor.is_null() {
                data["supervisor"] = supervisor;
            }
            liveness_from_poll(&data)
        };

        assert_eq!(
            poll(
                "running",
                serde_json::json!({"status": "exited", "exit_code": 1})
            ),
            Liveness::SupervisorExited { exit_code: Some(1) }
        );
        assert_eq!(
            poll(
                "running",
                serde_json::json!({"status": "running", "exit_code": null})
            ),
            Liveness::Running
        );
        // No session was recorded, so there is no axis to read. That is not a
        // death; the launch simply never started a supervisor.
        assert_eq!(
            poll("running", serde_json::json!({"status": "not_started"})),
            Liveness::Running
        );
        assert_eq!(poll("running", serde_json::Value::Null), Liveness::Running);
        // A failure to READ is never a death. The mirror of the bug the axis
        // exists to fix would be abandoning a healthy boot on one bad poll.
        assert_eq!(
            poll(
                "running",
                serde_json::json!({"status": "unknown", "reason": "Timeout"})
            ),
            Liveness::Running
        );
        // A stopped sandbox is the sandbox axis, and it wins: there is no
        // supervisor to have an opinion about.
        assert_eq!(
            poll(
                "stopped",
                serde_json::json!({"status": "exited", "exit_code": 0})
            ),
            Liveness::Exited { exit_code: None }
        );
    }
}
