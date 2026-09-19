//! Hosted Modal runtime: reserved `--hosted modal` selector and stub lifecycle.

mod allowlist;
mod exec;
mod logs;
mod sidecar;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use repobox_core::Result;
use repobox_core::paths::RepoboxPaths;
use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeStatus};
use repobox_core::stack_errors::StackErrorCode;
use uuid::Uuid;

use repobox_runtime_hosted::reap::{TerminateFailure, TerminateProof, TerminateRecorded};
use repobox_runtime_hosted::secrets::HostedSecretFile;
use repobox_runtime_hosted::{lock, reap, record};

use lock::CheckoutLock;
use reap::release_recorded_lock;
use record::{delete_hosted_record, list_hosted_records};
use sidecar::{
    IDLE_TIMEOUT_SECONDS, TTL_SECONDS, invoke, invoke_with_secret_file, invoke_within,
    sidecar_deadline, status_liveness_deadline,
};

/// The provider name every record, lock and bundle this crate writes carries.
pub const PROVIDER: &str = "modal";

// `write_hosted_secret_file` is deliberately **not** re-exported: it accepts
// the launcher-owned control names, so "a vault name can never be a control
// name" would stop being an invariant the moment a second producer could call
// it. `HostedSecretFile::write` is the only way in, and `compose_sandbox_env`
// is the only producer of what it writes.
pub use exec::HOSTED_EXEC_WORKDIR;
pub use logs::hosted_log_unavailable;
pub use repobox_runtime_hosted::lock::{
    CheckoutLock as HostedCheckoutLock, CheckoutLockOwner as HostedCheckoutLockOwner,
    CheckoutLockRef as HostedCheckoutLockRef, CheckoutLockRelease as HostedCheckoutLockRelease,
    CheckoutLockState as HostedCheckoutLockState,
};
pub use repobox_runtime_hosted::logs::{
    DEFAULT_HOSTED_LOG_SOURCE, HOSTED_LOG_DIR, HOSTED_LOG_SOURCES, HostedLogOutcome,
    hosted_log_path, resolve_hosted_log_source,
};
pub use repobox_runtime_hosted::ready::{
    DEFAULT_READY_BUDGET_SECONDS, GATEWAY_HEALTH_PATH, Liveness, LivenessProbe, MINIO_HEALTH_PATH,
    ReadinessProbe, ReadyBudget, ReadyLeg, binding_health, class_is_ready,
    gate_skipped_by_environment, health_url, observe_readiness, readiness_from_class,
    status_probe_enabled, wait_until_ready,
};
pub use repobox_runtime_hosted::reap::{
    HostedReapObserver, HostedReapOutcome, HostedReapPlan, HostedReapReport, HostedReapSelection,
    HostedSandboxRow,
};
pub use repobox_runtime_hosted::record::{
    HostedRecord, mark_hosted_record_ready, write_hosted_record,
};
pub use repobox_runtime_hosted::runtime::{
    HostedExec, HostedRuntime, HostedRuntimeRegistry, LogSink as HostedLogSink, Termination,
    UnreapedSandbox,
};
pub use repobox_runtime_hosted::secrets::{
    SECRET_ALLOWLIST, SECRET_FILE_ENV, compose_sandbox_env, hosted_frontend_root,
    insert_database_url, overlay_secret_allowlist, refuse_frontend_npmrc, refuse_npmrc_tree,
};
pub use repobox_runtime_hosted::supervisor::{
    DevLoginSecretSource, HOSTED_START_SCRIPT, SUPERVISOR_CONTROL_NAMES, SUPERVISOR_DATA_MODE_SEED,
    SUPERVISOR_DB_POSTGRES, SUPERVISOR_DB_XATA, SUPERVISOR_GENERATED_NAMES, SUPERVISOR_STACK_FULL,
    SeedRole, SupervisorContract, classify_seed_role, is_supervisor_control,
    is_supervisor_generated, seed_role_for_checkout, supervisor_control_env,
};
pub use sidecar::{StreamSink as HostedStreamSink, TTL_SECONDS as HOSTED_TTL_SECONDS};

/// The Modal-record view of every `repobox-runtime-hosted` entry point that
/// now takes a provider. Each one is this crate's provider applied to the
/// shared implementation, so `stack.rs` keeps the signatures it had.
pub fn record_path(
    paths: &RepoboxPaths,
    workspace_id: Uuid,
    environment: &str,
    launch_id: &str,
) -> PathBuf {
    record::record_path(paths, PROVIDER, workspace_id, environment, launch_id)
}

/// Every hosted Modal record file on this machine.
pub fn walk_hosted_records(paths: &RepoboxPaths) -> Option<Vec<record::HostedRecordFile>> {
    record::walk_hosted_records(paths, PROVIDER)
}

/// Where a Modal launch's post-allowlist plaintext bundle lives.
pub fn hosted_secret_directory(paths: &RepoboxPaths) -> PathBuf {
    repobox_runtime_hosted::secrets::hosted_secret_directory(paths, PROVIDER)
}

/// Remove Modal bundles whose owning launch is provably gone.
pub fn sweep_orphaned_hosted_secret_files(paths: &RepoboxPaths) -> usize {
    repobox_runtime_hosted::secrets::sweep_orphaned_hosted_secret_files(paths, PROVIDER)
}

/// Every hosted Modal sandbox recorded on this machine, as a read surface.
pub fn list_hosted_sandboxes(
    paths: &RepoboxPaths,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<Vec<HostedSandboxRow>> {
    reap::list_hosted_sandboxes(paths, PROVIDER, now)
}

/// Classify every hosted Modal record against its own expiry.
pub fn plan_hosted_reap(
    paths: &RepoboxPaths,
    older_than: chrono::Duration,
    now: chrono::DateTime<chrono::Utc>,
) -> HostedReapReport {
    reap::plan_hosted_reap(paths, PROVIDER, older_than, now)
}

/// Execute a Modal reap plan.
pub async fn reap_hosted_records(
    paths: &RepoboxPaths,
    report: HostedReapReport,
    observer: &mut dyn HostedReapObserver,
) -> HostedReapReport {
    reap::reap_hosted_records(paths, PROVIDER, report, observer, &ModalTerminator).await
}

/// The reap's provider seam: Modal's `terminate` verb and nothing else.
struct ModalTerminator;

#[async_trait]
impl TerminateRecorded for ModalTerminator {
    async fn terminate(
        &self,
        request: &serde_json::Value,
    ) -> std::result::Result<TerminateProof, TerminateFailure> {
        terminate_recorded(request).await
    }
}

/// Exact `--hosted` token reserved as a whole-stack runtime selector.
pub const HOSTED_RUNTIME_TOKEN_MODAL: &str = "modal";
const HOSTED_FRONTEND_ROOT_ENV: &str = "NEURA_MODAL_FRONTEND_ROOT";
/// The bake's stack shape. Same constant the injected `NEURA_SANDBOX_STACK`
/// carries, so the image and the supervisor can never disagree about it.
const HOSTED_STACK: &str = SUPERVISOR_STACK_FULL;

/// Reserved runtime selector intercepted after clap parse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostedRuntimeSelector {
    Modal,
}

/// Strip every exact `modal` token from `--hosted` values.
pub fn extract_hosted_runtime(
    hosted: &[String],
) -> Result<(Option<HostedRuntimeSelector>, Vec<String>)> {
    let mut selector = None;
    let mut remaining = Vec::new();
    for value in hosted {
        if value == HOSTED_RUNTIME_TOKEN_MODAL {
            selector = Some(HostedRuntimeSelector::Modal);
        } else {
            remaining.push(value.clone());
        }
    }
    Ok((selector, remaining))
}

pub struct ModalRuntime {
    instance: String,
    checkout: PathBuf,
    workspace_id: Uuid,
    environment: String,
    paths: RepoboxPaths,
    frontend_root: PathBuf,
    db_mode: String,
}

/// Proof that [`ModalRuntime::preflight`] ran and refused nothing.
///
/// Only `preflight` can build one, and `launch_stub_with_secrets` consumes
/// one, so a launch cannot skip the refusals — and a caller that materializes
/// secrets before launching is forced to put them after the refusals.
#[derive(Debug)]
#[must_use = "a preflight is proof for a launch; dropping it wastes the walk"]
pub struct HostedPreflight {
    _sealed: (),
}

pub struct HostedLaunch {
    pub launch_id: String,
    pub record_path: PathBuf,
    pub record: HostedRecord,
    pub cache_hit: bool,
    pub db_mode: String,
    pub stack: String,
}

impl ModalRuntime {
    pub fn for_workspace(
        checkout: PathBuf,
        workspace_id: Uuid,
        environment: impl Into<String>,
        paths: RepoboxPaths,
    ) -> Self {
        let environment = environment.into();
        let frontend_root = hosted_frontend_root(
            &checkout,
            std::env::var_os(HOSTED_FRONTEND_ROOT_ENV)
                .map(PathBuf::from)
                .as_deref(),
            None,
        );
        Self {
            instance: format!("modal:{environment}"),
            checkout,
            workspace_id,
            environment,
            paths,
            frontend_root,
            db_mode: "postgres".to_owned(),
        }
    }

    pub fn with_bake(mut self, frontend_root: PathBuf, db_mode: impl Into<String>) -> Self {
        self.frontend_root = frontend_root;
        self.db_mode = db_mode.into();
        self
    }

    /// The environment this runtime's records and checkout lock are scoped to.
    pub fn environment(&self) -> &str {
        &self.environment
    }

    pub fn has_records(&self) -> Result<bool> {
        Ok(
            !list_hosted_records(&self.paths, PROVIDER, self.workspace_id, &self.environment)?
                .is_empty(),
        )
    }

    /// Whether this checkout still holds a hosted launch lock, record or not.
    ///
    /// Checkout-scoped: true for a lock taken out by *any* environment. Use
    /// [`Self::checkout_lock_owned_here`] before acting on it.
    pub fn checkout_lock_held(&self) -> bool {
        CheckoutLock::is_held(&self.paths, &self.checkout)
    }

    /// Whether this checkout holds a hosted launch lock that *this*
    /// environment's teardown may clear.
    ///
    /// A lock without a record is exactly the stranded state ADR 0001 §8's
    /// "release the checkout lock on down" clause exists to clear — but only for
    /// the environment that took it out. `stack down --environment other` must
    /// not release a live launch's lock, or a second `stack up` from the same
    /// checkout would start a second billed sandbox (ADR 0001:413).
    pub fn checkout_lock_owned_here(&self) -> bool {
        CheckoutLock::is_held_by(&self.paths, &self.checkout, &self.environment)
    }

    /// Whether this checkout holds a lock whose owning environment cannot be
    /// read. `stack down` must still *see* it — otherwise `--force`, the one
    /// thing that clears it, could never reach it — even though no
    /// environment-scoped teardown may remove it.
    pub fn checkout_lock_owner_unknown(&self) -> bool {
        CheckoutLock::owner_unknown(&self.paths, &self.checkout)
    }

    pub fn checkout_lock_path(&self) -> PathBuf {
        CheckoutLock::path_for(&self.paths, &self.checkout)
    }

    /// Release this checkout's lock after a launch whose sandbox the control
    /// plane has **proven** dead.
    ///
    /// ADR 0001 §8 already releases the lock on a failed *create*, for the
    /// reason spelled out in [`Self::launch_stub_with_secrets`]: holding it
    /// alongside a record nothing can use deadlocks the checkout. A launch
    /// whose sandbox was created and then observed exited is that same state
    /// one step later, and it deadlocked exactly the same way — every later
    /// `stack up` refused with `hosted_checkout_lock_held`, whose own recovery
    /// is a teardown of a launch that has nothing left to run.
    ///
    /// Call this **only** on a proven exit. A launch that merely ran out of
    /// readiness budget may still own a live, billed sandbox, and the lock is
    /// the one thing stopping a second `stack up` from creating a second one.
    ///
    /// Released **by identity**, never by environment. Matching on the
    /// environment would release whatever lock that environment holds *now*,
    /// and this call can arrive arbitrarily late — a `stack down` or a
    /// `stack prune` may already have cleared this launch's lock and a
    /// replacement `stack up` may already hold a new one. Releasing that would
    /// let a third launch run concurrently with the second and bill a second
    /// sandbox, which is the exact failure the lock exists to prevent. The
    /// nonce this launch recorded before `create` is what makes the removal an
    /// identity operation, so a replacement lock reports `superseded` and is
    /// left where it is.
    ///
    /// Returns the same release token vocabulary as `stack prune`, including
    /// `unrecorded` for a record written before `checkout_lock` shipped: a
    /// launch that cannot name its lock releases nothing rather than guessing.
    pub fn release_checkout_lock_for_exited_sandbox(&self, record: &HostedRecord) -> String {
        release_recorded_lock(&self.paths, record.checkout_lock.as_ref())
    }

    /// Every hosted launch record for this workspace and environment, newest
    /// launch first. This is the durable fact the read surfaces answer from:
    /// the hosted path never writes `stack/state.json`, so `status`, `url`,
    /// and `list` would otherwise deny a live sandbox exists.
    pub fn records(&self) -> Result<Vec<HostedRecord>> {
        let mut records =
            list_hosted_records(&self.paths, PROVIDER, self.workspace_id, &self.environment)?
                .into_iter()
                .map(|(_, _, record)| record)
                .collect::<Vec<_>>();
        records.sort_by_key(|record| std::cmp::Reverse(record.launched_at));
        Ok(records)
    }

    /// The newest hosted launch record, if this checkout has one.
    pub fn latest_record(&self) -> Result<Option<HostedRecord>> {
        Ok(self.records()?.into_iter().next())
    }

    /// Every refusal that must precede materializing secrets.
    ///
    /// The checkout must carry the certified entrypoint and no `.npmrc` in
    /// either tree may hold a literal credential.  Both are local, cheap, and
    /// named — and a caller that has to fetch a bundle before it can launch
    /// must run them **first**, or a refused launch has already pulled every
    /// declared path out of the secret store for nothing.  Returning a token
    /// the launch consumes keeps that ordering enforced by the type system
    /// instead of by a comment, and keeps the tree walked exactly once.
    pub fn preflight(&self) -> Result<HostedPreflight> {
        ensure_hosted_start_script(&self.checkout)?;
        refuse_npmrc_tree(&self.checkout)?;
        if self.frontend_root != self.checkout {
            refuse_npmrc_tree(&self.frontend_root)?;
        }
        Ok(HostedPreflight { _sealed: () })
    }

    pub async fn launch_stub(&self) -> Result<HostedLaunch> {
        let preflight = self.preflight()?;
        self.launch_stub_with_secrets(preflight, None).await
    }

    /// Launch, taking the composed sandbox environment **by value**.
    ///
    /// The bundle is handed over in memory and only reaches disk inside
    /// `create_reserved_sandbox`, immediately before the sidecar that consumes
    /// it is spawned.  Everything that can refuse a launch — the start-script
    /// check and the `.npmrc` walks (already proven by `preflight`), the
    /// checkout lock, the reservation record — runs first, so none of those
    /// failure paths can orphan a plaintext file.
    pub async fn launch_stub_with_secrets(
        &self,
        _preflight: HostedPreflight,
        secrets: Option<&BTreeMap<String, String>>,
    ) -> Result<HostedLaunch> {
        // A killed launch cannot unlink its own bundle; sweep before taking
        // the lock so every `stack up` reaps whatever a dead one stranded.
        // Safe to run while other checkouts are launching: the sweep reaps by
        // launch-id ownership, and this launch's own record does not exist yet.
        sweep_orphaned_hosted_secret_files(&self.paths);
        let lock = CheckoutLock::acquire(&self.paths, &self.checkout, &self.environment)?;
        // RAII: every `?` and every early return below releases the checkout
        // lock, which is ADR 0001 §8's "Release the checkout lock on down or
        // failed create". Only a launch that produced a sandbox retains it.
        //
        // A failed create can leave its reservation record behind when
        // terminate could not prove the sandbox never existed, and the lock is
        // released anyway. That is deliberate and it is the ADR's call: the
        // alternative — holding the lock alongside the record — deadlocks the
        // checkout on the failure path, and the surviving record is the handle
        // `stack prune` and `stack down --force` already use to reap the
        // sandbox that might still be billing.
        let launch = self.create_reserved_sandbox(secrets, &lock).await?;
        lock.retain();
        Ok(launch)
    }

    /// Ask the control plane whether a recorded sandbox is still running.
    ///
    /// Liveness, not readiness: `Sandbox.poll()` answers about the sandbox's
    /// *task*, which is the question the audit's readiness gate never asked
    /// while it probed a dead sandbox's gateway for four minutes.
    ///
    /// This never returns an error. A poll that could not be made is
    /// [`Liveness::Unknown`], because a sidecar hiccup is not evidence a billed
    /// sandbox died, and failing a launch or reporting a corpse on one would be
    /// a worse lie than the one it exists to prevent. A record with no
    /// `sandbox_id` describes a reservation rather than a sandbox and is
    /// [`Liveness::NotChecked`] — there is nothing to poll.
    ///
    /// This is the **launch-path** poll and it runs under the bound its caller
    /// hands it — for the readiness gate, the smaller of the gate's liveness
    /// ceiling and the readiness budget still left. Never the bare
    /// control-plane deadline: `stack up` is waiting on a budget measured in
    /// minutes, and a poll begun near the end of it under a 300s deadline is
    /// how that budget gets overshot. `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`
    /// can still lower it further, as it can for
    /// [`Self::observe_sandbox_liveness_for_status`]; nothing can raise it.
    pub async fn observe_sandbox_liveness_within(
        &self,
        record: &HostedRecord,
        deadline: Duration,
    ) -> Liveness {
        self.poll_liveness(record, deadline.min(sidecar_deadline("poll")))
            .await
    }

    /// The same poll under a read surface's short ceiling.
    ///
    /// `stack status` was a bounded read before liveness existed — one HTTP
    /// probe, one 10s request timeout — and it stays one. A poll that does not
    /// answer inside `status_liveness_deadline` is [`Liveness::Unknown`],
    /// which is exactly what an unmade observation means, rather than a status
    /// call that blocks for the launch-path budget.
    pub async fn observe_sandbox_liveness_for_status(&self, record: &HostedRecord) -> Liveness {
        self.poll_liveness(record, status_liveness_deadline()).await
    }

    async fn poll_liveness(&self, record: &HostedRecord, deadline: Duration) -> Liveness {
        let Some(sandbox_id) = record
            .sandbox_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return Liveness::NotChecked;
        };
        match invoke_within(
            "poll",
            &serde_json::json!({ "sandbox_id": sandbox_id }),
            deadline,
        )
        .await
        {
            Ok(response) => liveness_from_poll(&response),
            Err(error) => Liveness::Unknown {
                reason: bounded_reason(&error.message),
            },
        }
    }

    pub async fn terminate_stub(&self) -> Result<Vec<String>> {
        Ok(self.terminate_records(false).await?.deleted)
    }

    /// Tear down every hosted record for this workspace + environment.
    ///
    /// Terminate-by-recorded-id is attempted first for each record. Without
    /// `force`, a record whose sandbox death cannot be proven is kept together
    /// with the checkout lock and reported as `hosted_terminate_unproven`. With
    /// `force`, the local record and the lock are cleared anyway and the
    /// still-unproven sandbox is reported to the caller so the operator learns
    /// it may keep billing until its TTL.
    pub async fn terminate_records(&self, force: bool) -> Result<Termination> {
        let mut deleted = Vec::new();
        let mut unreaped = Vec::new();
        for (launch_id, path, record) in
            list_hosted_records(&self.paths, PROVIDER, self.workspace_id, &self.environment)?
        {
            match self.terminate_recorded_sandbox(&launch_id, &record).await {
                Ok(()) => {
                    delete_hosted_record(&path)?;
                    deleted.push(launch_id);
                }
                Err(reason) if force => {
                    delete_hosted_record(&path)?;
                    unreaped.push(UnreapedSandbox {
                        launch_id,
                        sandbox_id: record.sandbox_id.clone(),
                        sandbox_name: record.sandbox_name.clone(),
                        reason,
                    });
                }
                Err(reason) => {
                    return Err(StackErrorCode::HostedTerminateUnproven.error(format!(
                        "hosted Modal terminate could not prove sandbox `{}` is gone ({reason}); the record `{}` and the checkout lock `{}` were kept. Re-run `repobox stack down --environment {} --force` to clear them.",
                        record.sandbox_name,
                        path.display(),
                        self.checkout_lock_path().display(),
                        self.environment
                    )));
                }
            }
        }
        // The checkout lock is not released here. It is checkout-scoped and
        // provider-free, so `stack down` releases it once after every provider
        // that held a record has been torn down; releasing it per provider
        // would have the second teardown report `absent` for a lock the first
        // had just cleared. An unproven terminate returns above and keeps it,
        // which is the whole point of that refusal.
        Ok(Termination { deleted, unreaped })
    }

    /// Best-effort terminate by the recorded sandbox id. `Err` carries a bounded,
    /// already-redacted reason suitable for an error message.
    async fn terminate_recorded_sandbox(
        &self,
        launch_id: &str,
        record: &HostedRecord,
    ) -> std::result::Result<(), String> {
        terminate_recorded(&sidecar_request(
            self,
            launch_id,
            record,
            record.sandbox_id.clone(),
        ))
        .await
        .map(|_proof| ())
        .map_err(|failure| failure.reason)
    }

    async fn create_reserved_sandbox(
        &self,
        secrets: Option<&BTreeMap<String, String>>,
        lock: &CheckoutLock,
    ) -> Result<HostedLaunch> {
        let launch_id = Uuid::new_v4().to_string();
        let sandbox_name = format!("rbx-{launch_id}");
        let mut record = HostedRecord::reservation_for(
            PROVIDER,
            &sandbox_name,
            self.workspace_id,
            &self.environment,
        );
        // Stamped on the *reservation*, before create is called: a launch that
        // dies mid-create leaves the record behind by design (ADR 0001 §8), and
        // that record is the only handle a later `stack prune` has on the lock
        // this launch is holding. Filling it in after create would leave
        // exactly the crash window the reap exists to close.
        record.checkout_lock = Some(lock.identity());
        let path = record_path(
            &self.paths,
            self.workspace_id,
            &self.environment,
            &launch_id,
        );
        write_hosted_record(&path, &record)?;
        if let Err(error) =
            invoke("reserve", &sidecar_request(self, &launch_id, &record, None)).await
        {
            let _ = delete_hosted_record(&path);
            return Err(error);
        }
        // Last possible moment: the bundle exists on disk only across the
        // sidecar invocation below, and the guard unlinks it on every exit.
        let secret_file = match secrets {
            Some(secrets) => {
                match HostedSecretFile::write(&self.paths, PROVIDER, &launch_id, secrets) {
                    Ok(file) => Some(file),
                    Err(error) => {
                        let _ = delete_hosted_record(&path);
                        return Err(error);
                    }
                }
            }
            None => None,
        };
        let created = invoke_with_secret_file(
            "create",
            &sidecar_request(self, &launch_id, &record, None),
            secret_file.as_ref().map(HostedSecretFile::path),
        )
        .await;
        if let Some(file) = secret_file {
            file.remove();
        }
        match created {
            Ok(created) => {
                let sandbox_id = created
                    .get("sandbox_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let Some(sandbox_id) = sandbox_id else {
                    let _ = terminate_and_delete_if_proven(self, &launch_id, &path, &record, None)
                        .await;
                    return Err(StackErrorCode::HostedSdkUnavailable
                        .error("Modal sidecar create did not return a sandbox_id"));
                };
                record.sandbox_id = Some(sandbox_id);
                if let Some(name) = created
                    .get("sandbox_name")
                    .and_then(serde_json::Value::as_str)
                {
                    record.sandbox_name = name.to_owned();
                }
                record.db_mode = Some(
                    created
                        .get("db_mode")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(&self.db_mode)
                        .to_owned(),
                );
                if let Err(error) = persist_create_tunnels(&mut record, &created) {
                    let _ = terminate_and_delete_if_proven(
                        self,
                        &launch_id,
                        &path,
                        &record,
                        record.sandbox_id.clone(),
                    )
                    .await;
                    return Err(error);
                }
                if let Err(error) = write_hosted_record(&path, &record) {
                    let _ = terminate_and_delete_if_proven(
                        self,
                        &launch_id,
                        &path,
                        &record,
                        record.sandbox_id.clone(),
                    )
                    .await;
                    return Err(error);
                }
                Ok(HostedLaunch {
                    launch_id,
                    record_path: path,
                    record,
                    cache_hit: created
                        .get("cache_hit")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    db_mode: created
                        .get("db_mode")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(&self.db_mode)
                        .to_owned(),
                    stack: created
                        .get("stack")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(HOSTED_STACK)
                        .to_owned(),
                })
            }
            Err(error) => {
                let _ = terminate_and_delete_if_proven(
                    self,
                    &launch_id,
                    &path,
                    &record,
                    record.sandbox_id.clone(),
                )
                .await;
                Err(error)
            }
        }
    }
}

/// Refuse launch when the platform supervisor script is not in the checkout.
pub fn ensure_hosted_start_script(checkout: &Path) -> Result<PathBuf> {
    let path = checkout.join(HOSTED_START_SCRIPT);
    if path.is_file() {
        Ok(path)
    } else {
        Err(StackErrorCode::HostedStartScriptMissing.error(
            "checkout is missing scripts/modal_neura_start.sh; hosted Modal bake cannot start",
        ))
    }
}

async fn terminate_and_delete_if_proven(
    runtime: &ModalRuntime,
    launch_id: &str,
    path: &Path,
    record: &HostedRecord,
    sandbox_id: Option<String>,
) -> Result<()> {
    let response = invoke(
        "terminate",
        &sidecar_request(runtime, launch_id, record, sandbox_id),
    )
    .await?;
    if !terminate_response_proves_identity(&response) {
        return Err(StackErrorCode::HostedTerminateUnproven
            .error("hosted Modal terminate did not prove a sandbox_id; the record was kept"));
    }
    delete_hosted_record(path)
}

/// Terminate one recorded sandbox through the sidecar, best effort.
///
/// The single place any path asks Modal to kill a recorded launch, so teardown,
/// a failed create's rollback, and the machine-wide TTL reap can never disagree
/// about what counts as proof: a returned sandbox id, and nothing weaker.
/// `Err` carries a bounded, already-redacted reason and the code behind it.
///
/// A request whose `sandbox_id` is null is the unproven-reservation case: the
/// sidecar's `recover_sandbox_id` ladder (`Sandbox.list()` by name, then
/// `Sandbox.from_name`) resolves an id from the recorded sandbox name, and a
/// `hosted_sidecar_failed` is what "the ladder found nothing" looks like here.
async fn terminate_recorded(
    request: &serde_json::Value,
) -> std::result::Result<TerminateProof, TerminateFailure> {
    match invoke("terminate", request).await {
        Ok(response) => {
            let Some(sandbox_id) = proven_sandbox_id(&response) else {
                return Err(TerminateFailure {
                    code: StackErrorCode::HostedTerminateUnproven.code().to_owned(),
                    reason: "the sidecar returned no sandbox_id".to_owned(),
                });
            };
            Ok(TerminateProof {
                sandbox_id,
                already_gone: response
                    .get("already_gone")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            })
        }
        Err(error) => Err(TerminateFailure {
            reason: bounded_reason(&error.message),
            code: error.code,
        }),
    }
}

/// Keep a nested failure reason short enough to stay readable inside an error
/// envelope. The input is already secret-redacted by the sidecar layer.
pub(crate) fn bounded_reason(reason: &str) -> String {
    const LIMIT: usize = 240;
    let collapsed = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= LIMIT {
        return collapsed;
    }
    let kept = collapsed.chars().take(LIMIT).collect::<String>();
    format!("{kept}…")
}

/// A [`LivenessProbe`] over one recorded sandbox.
///
/// The `async_trait` impl lives here rather than in the CLI so the crate that
/// owns "what a poll means" also owns how a gate consumes it; the CLI supplies
/// only `on_observe`, which is where the `hosted_liveness` event is written.
/// The callback runs on every observation, including `Unknown`, so a stream
/// reader can tell a failed check apart from one that never happened. That is
/// also why the poll honours the deadline the gate hands it: an observation the
/// gate had to drop at its own backstop is a future that no longer exists, and
/// a dropped future cannot emit its event.
pub struct RecordedSandboxLiveness<'a> {
    runtime: &'a ModalRuntime,
    record: &'a HostedRecord,
    on_observe: &'a (dyn Fn(&Liveness) + Sync),
}

impl<'a> RecordedSandboxLiveness<'a> {
    pub fn new(
        runtime: &'a ModalRuntime,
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

#[async_trait]
impl LivenessProbe for RecordedSandboxLiveness<'_> {
    async fn observe(&self, deadline: Duration) -> Liveness {
        let liveness = self
            .runtime
            .observe_sandbox_liveness_within(self.record, deadline)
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

/// Read a sidecar `poll` response as a liveness verdict.
///
/// `running` is the discriminator and it is required: a response that omits it
/// proves nothing, and defaulting either way would either invent a death (and
/// fail a healthy launch) or invent a life (the bug this replaces). `Exited`
/// keeps `returncode` optional because a provider can report a finished task
/// without one, and `None` there must not read as exit `0`.
fn liveness_from_poll(response: &serde_json::Value) -> Liveness {
    match response.get("running").and_then(serde_json::Value::as_bool) {
        Some(true) => Liveness::Running,
        Some(false) => Liveness::Exited {
            exit_code: response
                .get("returncode")
                .and_then(serde_json::Value::as_i64),
        },
        None => Liveness::Unknown {
            reason: "the Modal sidecar poll reported no liveness".to_owned(),
        },
    }
}

fn terminate_response_proves_identity(response: &serde_json::Value) -> bool {
    proven_sandbox_id(response).is_some()
}

/// The non-empty sandbox id a terminate response proves, if it proves one.
fn proven_sandbox_id(response: &serde_json::Value) -> Option<String> {
    response
        .get("sandbox_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn sidecar_request(
    runtime: &ModalRuntime,
    launch_id: &str,
    record: &HostedRecord,
    sandbox_id: Option<String>,
) -> serde_json::Value {
    serde_json::json!({
        "launch_id": launch_id,
        "sandbox_name": record.sandbox_name,
        "sandbox_id": sandbox_id,
        "workspace_id": record.workspace_id,
        "environment": record.environment,
        "host_id": record.host_id,
        "timeout_seconds": TTL_SECONDS,
        "idle_timeout_seconds": IDLE_TIMEOUT_SECONDS,
        "repo_root": runtime.checkout,
        "frontend_root": runtime.frontend_root,
        "db_mode": runtime.db_mode,
        "stack": HOSTED_STACK,
    })
}

fn https_without_query(raw: &str) -> Option<String> {
    let stripped = raw.split(['?', '#']).next().unwrap_or("").trim();
    (stripped.starts_with("https://") && !stripped.is_empty()).then(|| stripped.to_owned())
}

fn persist_create_tunnels(record: &mut HostedRecord, created: &serde_json::Value) -> Result<()> {
    let Some(tunnels) = created
        .get("tunnels")
        .and_then(serde_json::Value::as_object)
    else {
        return Err(StackErrorCode::HostedSdkUnavailable
            .error("Modal sidecar create did not return https tunnels for 8080 and 9000"));
    };
    for port in ["8080", "9000"] {
        let Some(url) = tunnels
            .get(port)
            .and_then(serde_json::Value::as_str)
            .and_then(https_without_query)
        else {
            return Err(StackErrorCode::HostedSdkUnavailable
                .error("Modal sidecar create did not return https tunnels for 8080 and 9000"));
        };
        record.tunnels.insert(port.to_owned(), url);
    }
    Ok(())
}

#[async_trait]
impl RuntimeDriver for ModalRuntime {
    fn name(&self) -> &'static str {
        "modal"
    }

    fn instance(&self) -> &str {
        &self.instance
    }

    async fn detect(&self, _repository: &Path) -> Result<RuntimeDetection> {
        Ok(RuntimeDetection {
            driver: self.name().to_owned(),
            ..RuntimeDetection::default()
        })
    }

    async fn status(&self) -> Result<RuntimeStatus> {
        Ok(RuntimeStatus {
            running: self.has_records()?,
            services: Vec::new(),
        })
    }

    async fn start(&self, environment: &BTreeMap<String, String>, _detach: bool) -> Result<()> {
        // Refuse before composing: this driver path has no vault round-trip of
        // its own, but the ordering is the same one `stack up` depends on.
        let preflight = self.preflight()?;
        let sandbox_env = compose_sandbox_env(
            environment,
            &supervisor_control_env(&SupervisorContract::from_db_mode(&self.db_mode), None),
        )?;
        self.launch_stub_with_secrets(preflight, Some(&sandbox_env))
            .await
            .map(|_| ())
    }

    async fn stop(&self) -> Result<()> {
        self.terminate_stub().await.map(|_| ())
    }

    /// Modal has no in-place restart, so this refuses rather than defers.
    ///
    /// `modal.Sandbox` exposes create, exec, terminate, and wait: the
    /// entrypoint *is* the sandbox, so "restart" could only be terminate +
    /// create, which produces a **different** sandbox — new id, new tunnels,
    /// possibly a re-baked image. ADR 0001 §13 already rejected that as v1
    /// restart ("Extra surface; can strand"), so the refusal is the shipped
    /// answer and its suggestion names the two commands that do the job
    /// honestly. Recorded as ADR 0001 deviation A9.
    async fn restart(&self, _service: Option<&str>) -> Result<()> {
        Err(StackErrorCode::HostedRestartUnsupported.error(
            "Modal has no in-place restart: a sandbox's entrypoint is the sandbox, so replacing it means terminating this one and creating a new one with a new id and new tunnels",
        ))
    }
}

/// Modal's half of the runtime-selection seam.
///
/// Every method here already existed as an inherent `ModalRuntime` method and
/// keeps its behaviour; the trait only makes them reachable through the record
/// that named this provider. `launch` is not among them — Modal bakes an image
/// and a synced-worktree provider does not, so §2.2 keeps launch off the trait
/// rather than making one of them lie about what it did.
#[async_trait(?Send)]
impl HostedRuntime for ModalRuntime {
    fn provider(&self) -> &'static str {
        PROVIDER
    }

    fn records(&self) -> Result<Vec<HostedRecord>> {
        Self::records(self)
    }

    async fn terminate_records(&self, force: bool) -> Result<Termination> {
        Self::terminate_records(self, force).await
    }

    async fn observe_sandbox_liveness_for_status(&self, record: &HostedRecord) -> Liveness {
        Self::observe_sandbox_liveness_for_status(self, record).await
    }

    async fn stream_hosted_logs<'a>(
        &'a self,
        record: &'a HostedRecord,
        source: &'a str,
        tail: usize,
        follow: bool,
        interrupt: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>,
        on_line: HostedLogSink<'a>,
    ) -> Result<HostedLogOutcome> {
        Self::stream_hosted_logs(self, record, source, tail, follow, interrupt, on_line).await
    }

    async fn exec<'a>(
        &'a self,
        record: &'a HostedRecord,
        sandbox_id: &'a str,
        argv: &'a [String],
        sink: HostedStreamSink<'a>,
    ) -> Result<HostedExec> {
        self.exec_in_sandbox(record, sandbox_id, argv, sink).await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HostedRuntimeSelector, Liveness, extract_hosted_runtime, https_without_query,
        liveness_from_poll, persist_create_tunnels, terminate_response_proves_identity,
    };
    use crate::record::HostedRecord;
    use repobox_core::stack_errors::StackErrorCode;
    use std::path::Path;
    use uuid::Uuid;

    #[test]
    fn missing_start_script_is_hosted_start_script_missing() {
        let error = super::ensure_hosted_start_script(Path::new("/tmp/does-not-exist-repobox"))
            .unwrap_err();
        assert_eq!(error.code, StackErrorCode::HostedStartScriptMissing.code());
    }

    #[test]
    fn extract_strips_every_exact_modal_token() {
        let hosted = ["search", "modal", "api", "modal"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let (selector, remaining) = extract_hosted_runtime(&hosted).expect("extract");
        assert_eq!(selector, Some(HostedRuntimeSelector::Modal));
        assert_eq!(remaining, ["search", "api"]);
    }

    #[test]
    fn terminate_response_without_sandbox_id_does_not_prove_identity() {
        assert!(!terminate_response_proves_identity(&serde_json::json!({
            "ok": true,
            "verb": "terminate",
            "sandbox_id": null
        })));
        assert!(!terminate_response_proves_identity(&serde_json::json!({
            "ok": true,
            "verb": "terminate"
        })));
        assert!(!terminate_response_proves_identity(&serde_json::json!({
            "ok": true,
            "sandbox_id": ""
        })));
        assert!(terminate_response_proves_identity(&serde_json::json!({
            "ok": true,
            "sandbox_id": "sb-1"
        })));
    }

    /// A poll response without `running` proves nothing. Defaulting it either
    /// way is a lie: `true` reproduces the audit's dead-sandbox claim, `false`
    /// would fail a healthy launch on a malformed line.
    #[test]
    fn a_poll_response_without_running_is_unknown_not_a_verdict() {
        assert_eq!(
            liveness_from_poll(&serde_json::json!({"ok": true, "running": true})),
            Liveness::Running
        );
        assert_eq!(
            liveness_from_poll(&serde_json::json!({"running": false, "returncode": 1})),
            Liveness::Exited { exit_code: Some(1) }
        );
        assert_eq!(
            liveness_from_poll(&serde_json::json!({"running": false})),
            Liveness::Exited { exit_code: None },
            "a death without a reported code is not exit 0"
        );
        assert_eq!(
            liveness_from_poll(&serde_json::json!({"running": false, "returncode": null})),
            Liveness::Exited { exit_code: None }
        );
        for malformed in [
            serde_json::json!({"ok": true}),
            serde_json::json!({"running": "yes"}),
            serde_json::json!({"running": null}),
        ] {
            assert!(
                matches!(liveness_from_poll(&malformed), Liveness::Unknown { .. }),
                "{malformed} must not become a verdict"
            );
        }
    }

    #[test]
    fn https_without_query_strips_query_and_rejects_non_https() {
        assert_eq!(
            https_without_query("https://gateway.example.modal.host?x=1#frag").as_deref(),
            Some("https://gateway.example.modal.host")
        );
        assert_eq!(https_without_query("http://insecure.example"), None);
        assert_eq!(https_without_query(""), None);
    }

    #[test]
    fn persist_create_tunnels_keeps_https_8080_and_9000_only() {
        let mut record = HostedRecord::reservation_for(
            crate::PROVIDER,
            "rbx-test",
            Uuid::nil(),
            "feature/modal",
        );
        persist_create_tunnels(
            &mut record,
            &serde_json::json!({
                "tunnels": {
                    "8080": "https://gateway.example.modal.host?drop=1",
                    "9000": "https://minio.example.modal.host?drop=2",
                    "22": "https://ignored.example.modal.host"
                }
            }),
        )
        .expect("tunnels");
        assert_eq!(
            record.tunnels.get("8080").map(String::as_str),
            Some("https://gateway.example.modal.host")
        );
        assert_eq!(
            record.tunnels.get("9000").map(String::as_str),
            Some("https://minio.example.modal.host")
        );
        assert!(!record.tunnels.contains_key("22"));
        assert!(
            persist_create_tunnels(
                &mut record,
                &serde_json::json!({ "tunnels": { "8080": "https://only-gateway.example" } })
            )
            .is_err()
        );
    }

    #[test]
    fn extract_leaves_binding_names_when_modal_is_absent() {
        let hosted = ["search"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let (selector, remaining) = extract_hosted_runtime(&hosted).expect("extract");
        assert_eq!(selector, None);
        assert_eq!(remaining, ["search"]);
    }
}
