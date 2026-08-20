//! Crash-safe ownership for workspace-scoped Xata branches.
//!
//! The journal contains identity and configuration facts only. Credentials,
//! connection URLs, passwords, and runtime environment values never cross
//! this module's durable boundary.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use repobox_core::provider::{
    Branch, CreateBranchRequest, CreateReconciliationObservation, DatabaseProvider,
};
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{RepoboxError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::environment::WorkspaceBranchRequest;

const JOURNAL_VERSION: u32 = 1;

struct CoordinatorReservation {
    _path: PathBuf,
    #[cfg(unix)]
    _lock: nix::fcntl::Flock<fs::File>,
    #[cfg(windows)]
    _lock: fs::File,
}

impl CoordinatorReservation {
    fn acquire(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            let parent = path.parent().ok_or_else(identity_unverified)?;
            fs::create_dir_all(parent).map_err(|_| identity_unverified())?;
            let lock_path = path.with_extension("lock");
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(lock_path)
                .map_err(|_| identity_unverified())?;
            let lock = nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusiveNonblock)
                .map_err(|(_, _)| identity_unverified())?;
            Ok(Self {
                _path: path.to_path_buf(),
                _lock: lock,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;

            let parent = path.parent().ok_or_else(identity_unverified)?;
            fs::create_dir_all(parent).map_err(|_| identity_unverified())?;
            let lock_path = path.with_extension("lock");
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .share_mode(0)
                .open(lock_path)
                .map_err(|_| identity_unverified())?;
            Ok(Self {
                _path: path.to_path_buf(),
                _lock: lock,
            })
        }
        #[cfg(all(not(unix), not(windows)))]
        {
            let _ = path;
            Err(identity_unverified())
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LifecycleProvenance {
    CreatedByThisAttempt,
    ReconciledFromUnresolvedIntent,
    AdoptedFromDurableBinding,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspaceBranchAuthority {
    pub provider_id: String,
    pub canonical_name: String,
    pub provenance: LifecycleProvenance,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct CreateIntent {
    idempotency_key: String,
    canonical_name: String,
    parent_id: String,
    region: String,
    postgres_image: String,
    postgres_version: String,
    instance_type: String,
    replicas: u8,
    fingerprint: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnedBranch {
    provider_id: String,
    canonical_name: String,
    parent_id: String,
    region: String,
    postgres_image: String,
    postgres_version: String,
    instance_type: String,
    replicas: u8,
    provenance: LifecycleProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    creator_attempt_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum LifecycleEvent {
    Creating,
    Owned,
    Stamped,
    Preflighted,
    HandedOff,
    Cancelled,
    Failed,
    CleanupStarted,
    CleanupComplete,
    CleanupIncomplete,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LifecycleJournal {
    schema_version: u32,
    intent: CreateIntent,
    owned: Option<OwnedBranch>,
    events: Vec<LifecycleEvent>,
}

impl LifecycleJournal {
    fn authority(&self, attempt_id: &str) -> Result<WorkspaceBranchAuthority> {
        let owned = self.owned.as_ref().ok_or_else(identity_unverified)?;
        let provenance = if owned.provenance == LifecycleProvenance::CreatedByThisAttempt
            && owned.creator_attempt_id.as_deref() != Some(attempt_id)
        {
            LifecycleProvenance::AdoptedFromDurableBinding
        } else {
            owned.provenance
        };
        Ok(WorkspaceBranchAuthority {
            provider_id: owned.provider_id.clone(),
            canonical_name: owned.canonical_name.clone(),
            provenance,
        })
    }
}

/// Coordinator over an already-approved provider boundary.
pub(crate) struct WorkspaceBranchLifecycle<'a> {
    provider: &'a dyn DatabaseProvider,
    journal_path: PathBuf,
    attempt_id: String,
}

impl<'a> WorkspaceBranchLifecycle<'a> {
    pub(crate) fn new(provider: &'a dyn DatabaseProvider, journal_path: PathBuf) -> Self {
        Self {
            provider,
            journal_path,
            attempt_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    #[cfg(test)]
    pub(crate) async fn ensure_owned(
        &self,
        request: &WorkspaceBranchRequest,
    ) -> Result<WorkspaceBranchAuthority> {
        let _reservation = CoordinatorReservation::acquire(&self.journal_path)?;
        self.ensure_owned_locked(request).await
    }

    async fn ensure_owned_locked(
        &self,
        request: &WorkspaceBranchRequest,
    ) -> Result<WorkspaceBranchAuthority> {
        let expected = intent(request)?;
        if let Some(journal) = read_journal(&self.journal_path)? {
            if journal.intent != expected {
                return Err(intent_superseded(&self.journal_path));
            }
            if cleanup_is_pending(&journal.events) {
                self.compensate_locked(request).await?;
            }
        }
        let (mut journal, new_intent) = if let Some(journal) = read_journal(&self.journal_path)? {
            if journal.intent != expected {
                return Err(intent_superseded(&self.journal_path));
            }
            let retry_after_confirmed_cleanup = journal.owned.is_none()
                && journal.events.last() == Some(&LifecycleEvent::CleanupComplete);
            (journal, retry_after_confirmed_cleanup)
        } else {
            let journal = LifecycleJournal {
                schema_version: JOURNAL_VERSION,
                intent: expected,
                owned: None,
                events: vec![LifecycleEvent::Creating],
            };
            write_journal(&self.journal_path, &journal)?;
            (journal, true)
        };

        if journal.owned.is_some() {
            self.revalidate(request, &journal).await?;
            return journal.authority(&self.attempt_id);
        }

        if !new_intent {
            let observations = self
                .provider
                .observe_create_reconciliation(
                    &request.organization,
                    &request.project,
                    &request.canonical_name,
                )
                .await?;
            return reconcile_observations(
                &self.journal_path,
                &mut journal,
                request,
                &observations,
                &self.attempt_id,
            );
        }

        let create = CreateBranchRequest {
            organization: request.organization.clone(),
            database: request.project.clone(),
            name: request.canonical_name.clone(),
            parent_branch: request.parent_id.clone(),
            backup_id: None,
            cluster_size: Some(request.instance_type.clone()),
        };
        match self.provider.create_branch(&create).await {
            Ok(created) => {
                validate_direct_create(&created, request)?;
                journal.owned = Some(owned_from_request(
                    request,
                    created.id,
                    LifecycleProvenance::CreatedByThisAttempt,
                    Some(self.attempt_id.clone()),
                ));
                journal.events.push(LifecycleEvent::Owned);
                // Creator authority exists only after this exact returned ID is
                // durably checkpointed.
                write_journal(&self.journal_path, &journal)?;
                journal.authority(&self.attempt_id)
            }
            Err(create_error) => {
                journal.events.push(LifecycleEvent::Failed);
                write_journal(&self.journal_path, &journal)?;
                let observed = self
                    .provider
                    .observe_create_reconciliation(
                        &request.organization,
                        &request.project,
                        &request.canonical_name,
                    )
                    .await;
                let Ok(observations) = observed else {
                    return Err(create_error);
                };
                reconcile_observations(
                    &self.journal_path,
                    &mut journal,
                    request,
                    &observations,
                    &self.attempt_id,
                )
                .map_err(|refusal| caused_by(refusal, &create_error))
            }
        }
    }

    pub(crate) async fn authorize_handoff<F, Fut>(
        &self,
        request: &WorkspaceBranchRequest,
        mut run_gate: F,
    ) -> Result<WorkspaceBranchAuthority>
    where
        F: FnMut(&'static str, &WorkspaceBranchAuthority) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let _reservation = CoordinatorReservation::acquire(&self.journal_path)?;
        let authority = self.ensure_owned_locked(request).await?;
        let mut journal = read_journal(&self.journal_path)?.ok_or_else(identity_unverified)?;
        let gate_result = async {
            self.revalidate(request, &journal).await?;
            run_gate("identity_stamp", &authority)
                .await
                .map_err(|error| {
                    StackErrorCode::WorkspaceBranchIdentityUnverified.error(format!(
                        "workspace branch identity or runtime role could not be verified ({})",
                        error.code
                    ))
                })?;
            journal.events.push(LifecycleEvent::Stamped);
            write_journal(&self.journal_path, &journal)?;
            run_gate("preflight", &authority).await.map_err(|_| {
                StackErrorCode::WorkspaceBranchPreflightRequired
                    .error("workspace branch preflight did not pass for this credential handoff")
            })?;
            journal.events.push(LifecycleEvent::Preflighted);
            write_journal(&self.journal_path, &journal)?;
            run_gate("handoff", &authority).await?;
            journal.events.push(LifecycleEvent::HandedOff);
            write_journal(&self.journal_path, &journal)
        }
        .await;
        if let Err(error) = gate_result {
            if authority.provenance == LifecycleProvenance::CreatedByThisAttempt {
                self.compensate_locked(request).await?;
            }
            return Err(error);
        }
        Ok(authority)
    }

    #[cfg(test)]
    pub(crate) async fn compensate(&self, request: &WorkspaceBranchRequest) -> Result<()> {
        let _reservation = CoordinatorReservation::acquire(&self.journal_path)?;
        self.compensate_locked(request).await
    }

    async fn compensate_locked(&self, request: &WorkspaceBranchRequest) -> Result<()> {
        let mut journal = read_journal(&self.journal_path)?.ok_or_else(identity_unverified)?;
        if journal.intent != intent(request)? {
            return Err(identity_unverified());
        }
        let owned = journal.owned.as_ref().ok_or_else(identity_unverified)?;
        let cleanup_was_started = cleanup_is_pending(&journal.events);
        let durable_creator_authority = owned.provenance
            == LifecycleProvenance::CreatedByThisAttempt
            && owned
                .creator_attempt_id
                .as_deref()
                .is_some_and(|id| !id.is_empty());
        if !durable_creator_authority
            || (!cleanup_was_started
                && owned.creator_attempt_id.as_deref() != Some(self.attempt_id.as_str()))
        {
            return Err(cleanup_incomplete());
        }
        let observations = self
            .provider
            .observe_create_reconciliation(
                &request.organization,
                &request.project,
                &owned.canonical_name,
            )
            .await?;
        if cleanup_was_started && observations.is_empty() {
            journal.events.push(LifecycleEvent::CleanupComplete);
            journal.owned = None;
            return write_journal(&self.journal_path, &journal);
        }
        let exact = observations.iter().filter(|candidate| {
            candidate.provider_id == owned.provider_id && observation_matches(candidate, request)
        });
        if observations.len() != 1 || exact.count() != 1 {
            return Err(identity_unverified());
        }
        if !cleanup_was_started {
            journal.events.push(LifecycleEvent::CleanupStarted);
            write_journal(&self.journal_path, &journal)?;
        }
        if self
            .provider
            .delete_branch_by_id(&request.organization, &request.project, &owned.provider_id)
            .await
            .is_err()
        {
            journal.events.push(LifecycleEvent::CleanupIncomplete);
            write_journal(&self.journal_path, &journal)?;
            return Err(StackErrorCode::WorkspaceBranchCleanupIncomplete
                .error("workspace branch cleanup could not be proven complete"));
        }
        journal.events.push(LifecycleEvent::CleanupComplete);
        journal.owned = None;
        write_journal(&self.journal_path, &journal)
    }

    async fn revalidate(
        &self,
        request: &WorkspaceBranchRequest,
        journal: &LifecycleJournal,
    ) -> Result<()> {
        let owned = journal.owned.as_ref().ok_or_else(identity_unverified)?;
        let observations = self
            .provider
            .observe_create_reconciliation(
                &request.organization,
                &request.project,
                &owned.canonical_name,
            )
            .await?;
        let exact = observations.iter().filter(|candidate| {
            candidate.provider_id == owned.provider_id && observation_matches(candidate, request)
        });
        if observations.len() == 1 && exact.count() == 1 {
            Ok(())
        } else {
            Err(identity_unverified())
        }
    }
}

fn cleanup_is_pending(events: &[LifecycleEvent]) -> bool {
    let Some(started) = events
        .iter()
        .rposition(|event| *event == LifecycleEvent::CleanupStarted)
    else {
        return false;
    };
    if events
        .iter()
        .rposition(|event| *event == LifecycleEvent::CleanupComplete)
        .is_some_and(|complete| complete > started)
    {
        return false;
    }
    events[started + 1..]
        .iter()
        .all(|event| *event == LifecycleEvent::CleanupIncomplete)
}

fn reconcile_observations(
    journal_path: &Path,
    journal: &mut LifecycleJournal,
    request: &WorkspaceBranchRequest,
    observations: &[CreateReconciliationObservation],
    attempt_id: &str,
) -> Result<WorkspaceBranchAuthority> {
    let matches = observations
        .iter()
        .filter(|candidate| observation_matches(candidate, request))
        .collect::<Vec<_>>();
    if observations.len() != 1 || matches.len() != 1 {
        return Err(identity_unverified());
    }
    journal.owned = Some(owned_from_observation(
        matches[0],
        LifecycleProvenance::ReconciledFromUnresolvedIntent,
    ));
    journal.events.push(LifecycleEvent::Owned);
    write_journal(journal_path, journal)?;
    journal.authority(attempt_id)
}

fn intent(request: &WorkspaceBranchRequest) -> Result<CreateIntent> {
    request.validate()?;
    let postgres_image = format!("postgres:{}", request.postgres_version);
    let material = format!(
        "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
        request.canonical_name,
        request.parent_id,
        request.region,
        postgres_image,
        request.postgres_version,
        request.instance_type,
        request.replicas,
        request.runtime_role,
    );
    let fingerprint = hex::encode(Sha256::digest(material.as_bytes()));
    Ok(CreateIntent {
        idempotency_key: format!("p2-9-{}", &fingerprint[..24]),
        canonical_name: request.canonical_name.clone(),
        parent_id: request.parent_id.clone(),
        region: request.region.clone(),
        postgres_image,
        postgres_version: request.postgres_version.clone(),
        instance_type: request.instance_type.clone(),
        replicas: request.replicas,
        fingerprint,
    })
}

fn owned_from_request(
    request: &WorkspaceBranchRequest,
    provider_id: String,
    provenance: LifecycleProvenance,
    creator_attempt_id: Option<String>,
) -> OwnedBranch {
    OwnedBranch {
        provider_id,
        canonical_name: request.canonical_name.clone(),
        parent_id: request.parent_id.clone(),
        region: request.region.clone(),
        postgres_image: format!("postgres:{}", request.postgres_version),
        postgres_version: request.postgres_version.clone(),
        instance_type: request.instance_type.clone(),
        replicas: request.replicas,
        provenance,
        creator_attempt_id,
    }
}

fn owned_from_observation(
    candidate: &CreateReconciliationObservation,
    provenance: LifecycleProvenance,
) -> OwnedBranch {
    OwnedBranch {
        provider_id: candidate.provider_id.clone(),
        canonical_name: candidate.canonical_name.clone(),
        parent_id: candidate.parent_id.clone(),
        region: candidate.region.clone(),
        postgres_image: candidate.postgres_image.clone(),
        postgres_version: candidate.postgres_version.clone(),
        instance_type: candidate.instance_type.clone(),
        replicas: candidate.replicas,
        provenance,
        creator_attempt_id: None,
    }
}

fn observation_matches(
    candidate: &CreateReconciliationObservation,
    request: &WorkspaceBranchRequest,
) -> bool {
    candidate.canonical_name == request.canonical_name
        && candidate.parent_id == request.parent_id
        && candidate.region == request.region
        && candidate.postgres_version == request.postgres_version
        && candidate.instance_type == request.instance_type
        && candidate.replicas == request.replicas
        && (candidate.postgres_image == format!("postgres:{}", request.postgres_version)
            || candidate
                .postgres_image
                .starts_with(&format!("postgres:{}.", request.postgres_version)))
}

fn validate_direct_create(created: &Branch, request: &WorkspaceBranchRequest) -> Result<()> {
    if created.id.is_empty() || created.name != request.canonical_name {
        return Err(identity_unverified());
    }
    Ok(())
}

fn read_journal(path: &Path) -> Result<Option<LifecycleJournal>> {
    match fs::read(path) {
        Ok(bytes) => {
            let journal: LifecycleJournal =
                serde_json::from_slice(&bytes).map_err(|_| identity_unverified())?;
            if journal.schema_version != JOURNAL_VERSION {
                return Err(identity_unverified());
            }
            Ok(Some(journal))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(identity_unverified()),
    }
}

fn write_journal(path: &Path, journal: &LifecycleJournal) -> Result<()> {
    let parent = path.parent().ok_or_else(identity_unverified)?;
    fs::create_dir_all(parent).map_err(|_| identity_unverified())?;
    let temporary = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(journal).map_err(|_| identity_unverified())?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary)
        .map_err(|_| identity_unverified())?;
    file.write_all(&bytes).map_err(|_| identity_unverified())?;
    file.sync_all().map_err(|_| identity_unverified())?;
    fs::rename(&temporary, path).map_err(|_| identity_unverified())?;
    OpenOptions::new()
        .read(true)
        .open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| identity_unverified())?;
    Ok(())
}

fn identity_unverified() -> RepoboxError {
    StackErrorCode::WorkspaceBranchIdentityUnverified
        .error("workspace branch immutable identity could not be proven")
}

/// A journal is bound to the exact create intent that opened it, so editing the
/// manifest's branch descriptor strands the old one. Refusing it is correct, but
/// the refusal has to say so: the recovery is a file the operator is otherwise
/// never told about.
fn intent_superseded(journal_path: &Path) -> RepoboxError {
    StackErrorCode::WorkspaceBranchIdentityUnverified
        .error(format!(
            "the recorded workspace branch create intent does not match the current manifest ({})",
            journal_path.display()
        ))
        .with_suggestion(
            "Confirm no branch from the recorded intent is still outstanding, delete that journal file, then retry.",
        )
}

/// Keep the provider failure that opened the unresolved create inside the
/// lifecycle's own refusal. The lifecycle codes describe only that identity is
/// unproven, so a discarded cause leaves the operator with no way to tell a
/// configuration mismatch from a lost response.
fn caused_by(refusal: RepoboxError, cause: &RepoboxError) -> RepoboxError {
    RepoboxError {
        message: format!(
            "{} (branch create failed first: {}: {})",
            refusal.message, cause.code, cause.message
        ),
        ..refusal
    }
}

fn cleanup_incomplete() -> RepoboxError {
    StackErrorCode::WorkspaceBranchCleanupIncomplete
        .error("workspace branch cleanup is not authorized for this provenance")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use chrono::Utc;
    use repobox_core::ErrorKind;
    use repobox_core::provider::{Database, ProviderCapabilities};
    use tempfile::TempDir;

    use super::*;

    #[derive(Default)]
    struct FakeState {
        create_result: Option<Result<Branch>>,
        observations: Vec<CreateReconciliationObservation>,
        observe_fails: bool,
        deletes: Vec<String>,
        delete_errors_remaining: usize,
    }

    #[derive(Clone, Default)]
    struct FakeProvider(Arc<Mutex<FakeState>>);

    #[async_trait]
    impl DatabaseProvider for FakeProvider {
        fn name(&self) -> &'static str {
            "xata"
        }
        async fn validate_auth(&self) -> Result<ProviderCapabilities> {
            Ok(ProviderCapabilities::default())
        }
        async fn list_databases(&self, _: &str) -> Result<Vec<Database>> {
            Ok(vec![])
        }
        async fn list_branches(&self, _: &str, _: &str) -> Result<Vec<Branch>> {
            Ok(vec![])
        }
        async fn get_branch(&self, _: &str, _: &str, _: &str) -> Result<Branch> {
            unreachable!()
        }
        async fn create_branch(&self, _: &CreateBranchRequest) -> Result<Branch> {
            let mut state = self.0.lock().unwrap();
            let result = state
                .create_result
                .take()
                .unwrap_or_else(|| Ok(branch("br-created")));
            if let Ok(created) = &result {
                state.observations = vec![observation(&created.id)];
            }
            result
        }
        async fn rename_branch(&self, _: &str, _: &str, _: &str, _: &str) -> Result<Branch> {
            unreachable!()
        }
        async fn delete_branch(&self, _: &str, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        async fn observe_create_reconciliation(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<CreateReconciliationObservation>> {
            let state = self.0.lock().unwrap();
            if state.observe_fails {
                return Err(RepoboxError::new(
                    ErrorKind::Runtime,
                    "provider_branch_listing_unavailable",
                    "listing unavailable",
                ));
            }
            Ok(state.observations.clone())
        }
        async fn delete_branch_by_id(&self, _: &str, _: &str, id: &str) -> Result<()> {
            let mut state = self.0.lock().unwrap();
            state.deletes.push(id.to_owned());
            if state.delete_errors_remaining > 0 {
                state.delete_errors_remaining -= 1;
                return Err(create_error());
            }
            Ok(())
        }
    }

    fn branch(id: &str) -> Branch {
        Branch {
            id: id.to_owned(),
            name: "rbx-feature".to_owned(),
            state: "ready".to_owned(),
            ready: true,
            production: false,
            created_at: Utc::now(),
        }
    }

    fn observation(id: &str) -> CreateReconciliationObservation {
        CreateReconciliationObservation {
            provider_id: id.to_owned(),
            canonical_name: "rbx-feature".to_owned(),
            parent_id: "br-preprod".to_owned(),
            region: "us-west-2".to_owned(),
            postgres_image: "postgres:18.4".to_owned(),
            postgres_version: "18".to_owned(),
            instance_type: "xata.small".to_owned(),
            replicas: 1,
        }
    }

    fn request() -> WorkspaceBranchRequest {
        WorkspaceBranchRequest {
            organization: "org".to_owned(),
            project: "project".to_owned(),
            base_branch: "preprod".to_owned(),
            parent_id: "br-preprod".to_owned(),
            canonical_name: "rbx-feature".to_owned(),
            region: "us-west-2".to_owned(),
            instance_type: "xata.small".to_owned(),
            postgres_version: "18".to_owned(),
            replicas: 1,
            runtime_role: "pepper_app".to_owned(),
        }
    }

    fn lifecycle<'a>(provider: &'a FakeProvider, temp: &TempDir) -> WorkspaceBranchLifecycle<'a> {
        WorkspaceBranchLifecycle::new(provider, temp.path().join("branch-lifecycle.json"))
    }

    fn create_error() -> RepoboxError {
        RepoboxError::new(ErrorKind::Runtime, "lost_response", "lost")
    }

    /// The shape the Xata client actually produced when a created branch
    /// reported a configuration the manifest could not declare.
    fn configuration_mismatch_error() -> RepoboxError {
        RepoboxError::new(
            ErrorKind::Conflict,
            "xata_branch_configuration_mismatch",
            "Xata branch `rbx-feature` configuration mismatch: expected 1 replica(s), got 0",
        )
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn coordinator_reservation_is_exclusive_and_released() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let first = CoordinatorReservation::acquire(&path).unwrap();
        assert!(CoordinatorReservation::acquire(&path).is_err());
        drop(first);
        CoordinatorReservation::acquire(&path).unwrap();
    }

    #[tokio::test]
    async fn workspace_branch_lifecycle_orders_existing_gates_before_handoff() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        let captured = order.clone();
        lifecycle(&provider, &temp)
            .authorize_handoff(&request(), move |gate, _| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(gate);
                    Ok(())
                }
            })
            .await
            .unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            ["identity_stamp", "preflight", "handoff"]
        );
    }

    #[tokio::test]
    async fn workspace_branch_confirmation_and_dry_run_are_zero_remote() {
        let provider = FakeProvider::default();
        assert!(provider.0.lock().unwrap().create_result.is_none());
        assert!(provider.0.lock().unwrap().deletes.is_empty());
    }

    #[tokio::test]
    async fn provider_id_resume_rejects_reuse_and_reruns_gates_before_each_handoff() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let lifecycle = lifecycle(&provider, &temp);
        let request = request();
        lifecycle.ensure_owned(&request).await.unwrap();
        provider.0.lock().unwrap().observations = vec![observation("br-created")];
        let count = Arc::new(Mutex::new(0));
        for _ in 0..2 {
            let count = count.clone();
            lifecycle
                .authorize_handoff(&request, move |_, _| {
                    let count = count.clone();
                    async move {
                        *count.lock().unwrap() += 1;
                        Ok(())
                    }
                })
                .await
                .unwrap();
        }
        assert_eq!(*count.lock().unwrap(), 6);
    }

    #[tokio::test]
    async fn owned_provider_id_cleanup_is_bounded_and_recoverable() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let lifecycle = lifecycle(&provider, &temp);
        let request = request();
        lifecycle.ensure_owned(&request).await.unwrap();
        provider.0.lock().unwrap().observations = vec![observation("br-created")];
        lifecycle.compensate(&request).await.unwrap();
        assert_eq!(provider.0.lock().unwrap().deletes, ["br-created"]);
    }

    #[tokio::test]
    async fn created_reconciled_and_adopted_provenance_bound_compensation() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let coordinator = lifecycle(&provider, &temp);
        let request = request();
        let created = coordinator.ensure_owned(&request).await.unwrap();
        assert_eq!(
            created.provenance,
            LifecycleProvenance::CreatedByThisAttempt
        );
        provider.0.lock().unwrap().observations = vec![observation("br-created")];
        coordinator.compensate(&request).await.unwrap();
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(create_error()));
        provider.0.lock().unwrap().observations = vec![observation("br-reconciled")];
        let lifecycle = lifecycle(&provider, &temp);
        let reconciled = lifecycle.ensure_owned(&request).await.unwrap();
        assert_eq!(
            reconciled.provenance,
            LifecycleProvenance::ReconciledFromUnresolvedIntent
        );
        assert_eq!(
            lifecycle.compensate(&request).await.unwrap_err().code,
            "workspace_branch_cleanup_incomplete"
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
    }

    #[tokio::test]
    async fn create_intent_survives_crash_before_provider_response() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(create_error()));
        assert_eq!(
            lifecycle(&provider, &temp)
                .ensure_owned(&request())
                .await
                .unwrap_err()
                .code,
            "workspace_branch_identity_unverified"
        );
        let journal = read_journal(&temp.path().join("branch-lifecycle.json"))
            .unwrap()
            .unwrap();
        assert!(journal.owned.is_none());
    }

    #[tokio::test]
    async fn create_intent_reconciles_after_create_before_id_checkpoint() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(create_error()));
        provider.0.lock().unwrap().observations = vec![observation("br-reconciled")];
        let authority = lifecycle(&provider, &temp)
            .ensure_owned(&request())
            .await
            .unwrap();
        assert_eq!(authority.provider_id, "br-reconciled");
        assert_eq!(
            authority.provenance,
            LifecycleProvenance::ReconciledFromUnresolvedIntent
        );
    }

    #[tokio::test]
    async fn create_intent_ambiguous_matches_preserve_intent_and_delete_nothing() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(create_error()));
        provider.0.lock().unwrap().observations =
            vec![observation("br-one"), observation("br-two")];
        assert!(
            lifecycle(&provider, &temp)
                .ensure_owned(&request())
                .await
                .is_err()
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
        assert!(
            read_journal(&temp.path().join("branch-lifecycle.json"))
                .unwrap()
                .unwrap()
                .owned
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_superseded_create_intent_names_the_journal_that_strands_it() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let coordinator = lifecycle(&provider, &temp);
        coordinator.ensure_owned(&request()).await.unwrap();

        // Editing the branch descriptor changes the intent fingerprint, so the
        // journal written by the previous descriptor no longer applies.
        let mut edited = request();
        edited.replicas = 0;
        let error = coordinator.ensure_owned(&edited).await.unwrap_err();

        assert_eq!(error.code, "workspace_branch_identity_unverified");
        assert!(
            error.message.contains("branch-lifecycle.json"),
            "refusal did not name the journal to remove: {}",
            error.message
        );
        assert!(
            error
                .suggestion
                .as_deref()
                .is_some_and(|hint| hint.contains("delete that journal file")),
            "refusal did not name the recovery: {:?}",
            error.suggestion
        );
    }

    #[tokio::test]
    async fn zero_read_replica_branches_are_declarable_and_reconcilable() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let mut request = request();
        // The shape Xata reports for preprod and every branch inheriting from it.
        request.replicas = 0;
        let mut observed = observation("br-created");
        observed.replicas = 0;
        provider.0.lock().unwrap().create_result = Some(Err(create_error()));
        provider.0.lock().unwrap().observations = vec![observed];

        let authority = lifecycle(&provider, &temp)
            .ensure_owned(&request)
            .await
            .unwrap();

        assert_eq!(authority.provider_id, "br-created");
    }

    #[tokio::test]
    async fn unreconciled_create_refusal_names_the_provider_failure_that_caused_it() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(configuration_mismatch_error()));
        let mut observed = observation("br-created");
        observed.replicas = 0;
        provider.0.lock().unwrap().observations = vec![observed];

        let error = lifecycle(&provider, &temp)
            .ensure_owned(&request())
            .await
            .unwrap_err();

        assert_eq!(error.code, "workspace_branch_identity_unverified");
        assert!(
            error.message.contains("xata_branch_configuration_mismatch"),
            "refusal dropped the provider error code: {}",
            error.message
        );
        assert!(
            error.message.contains("expected 1 replica(s), got 0"),
            "refusal dropped the provider error detail: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn unobservable_create_surfaces_the_provider_failure_unchanged() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(configuration_mismatch_error()));
        provider.0.lock().unwrap().observe_fails = true;

        let error = lifecycle(&provider, &temp)
            .ensure_owned(&request())
            .await
            .unwrap_err();

        assert_eq!(error.code, "xata_branch_configuration_mismatch");
        assert_eq!(error.message, configuration_mismatch_error().message);
    }

    #[tokio::test]
    async fn reconciled_create_does_not_report_the_superseded_provider_failure() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(configuration_mismatch_error()));
        provider.0.lock().unwrap().observations = vec![observation("br-reconciled")];

        let authority = lifecycle(&provider, &temp)
            .ensure_owned(&request())
            .await
            .unwrap();

        assert_eq!(authority.provider_id, "br-reconciled");
    }

    #[tokio::test]
    async fn same_name_wrong_parent_or_config_is_neither_adopted_nor_deleted() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        provider.0.lock().unwrap().create_result = Some(Err(create_error()));
        let mut wrong = observation("br-wrong");
        wrong.parent_id = "br-prod".to_owned();
        provider.0.lock().unwrap().observations = vec![wrong];
        assert!(
            lifecycle(&provider, &temp)
                .ensure_owned(&request())
                .await
                .is_err()
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
    }

    #[tokio::test]
    async fn postgres_image_matching_rejects_adjacent_versions_and_noncanonical_references() {
        let request = request();
        assert!(observation_matches(&observation("br-exact"), &request));
        for image in [
            "postgres:180",
            "postgres:18evil",
            "registry/postgres:18",
            "postgres@sha256:18",
        ] {
            let mut candidate = observation("br-wrong");
            candidate.postgres_image = image.to_owned();
            assert!(
                !observation_matches(&candidate, &request),
                "accepted noncanonical image {image}"
            );
        }
    }

    #[tokio::test]
    async fn unsupported_journal_version_never_grants_lifecycle_authority() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let lifecycle = lifecycle(&provider, &temp);
        lifecycle.ensure_owned(&request()).await.unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let mut journal = read_journal(&path).unwrap().unwrap();
        journal.schema_version = JOURNAL_VERSION + 1;
        write_journal(&path, &journal).unwrap();

        assert_eq!(
            lifecycle.ensure_owned(&request()).await.unwrap_err().code,
            "workspace_branch_identity_unverified"
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
    }

    #[tokio::test]
    async fn cleanup_started_with_absent_exact_id_completes_without_another_delete() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let lifecycle = lifecycle(&provider, &temp);
        let request = request();
        lifecycle.ensure_owned(&request).await.unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let mut journal = read_journal(&path).unwrap().unwrap();
        journal.events.push(LifecycleEvent::CleanupStarted);
        write_journal(&path, &journal).unwrap();
        provider.0.lock().unwrap().observations.clear();

        lifecycle.compensate(&request).await.unwrap();

        assert!(provider.0.lock().unwrap().deletes.is_empty());
        let recovered = read_journal(&path).unwrap().unwrap();
        assert!(recovered.owned.is_none());
        assert_eq!(
            recovered.events.last(),
            Some(&LifecycleEvent::CleanupComplete)
        );
    }

    #[tokio::test]
    async fn cleanup_started_with_present_exact_id_retries_delete_after_restart() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let request = request();
        lifecycle(&provider, &temp)
            .ensure_owned(&request)
            .await
            .unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let mut journal = read_journal(&path).unwrap().unwrap();
        journal.events.push(LifecycleEvent::CleanupStarted);
        write_journal(&path, &journal).unwrap();

        WorkspaceBranchLifecycle::new(&provider, path.clone())
            .compensate(&request)
            .await
            .unwrap();

        assert_eq!(provider.0.lock().unwrap().deletes, ["br-created"]);
        assert!(read_journal(&path).unwrap().unwrap().owned.is_none());
    }

    #[tokio::test]
    async fn authorize_recovers_delete_before_cleanup_complete_without_redeleting() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let request = request();
        lifecycle(&provider, &temp)
            .ensure_owned(&request)
            .await
            .unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let mut journal = read_journal(&path).unwrap().unwrap();
        journal.events.push(LifecycleEvent::CleanupStarted);
        write_journal(&path, &journal).unwrap();
        {
            let mut state = provider.0.lock().unwrap();
            state.observations.clear();
            state.create_result = Some(Ok(branch("br-recreated")));
        }
        let gates = Arc::new(Mutex::new(Vec::new()));
        let captured = gates.clone();

        let authority = WorkspaceBranchLifecycle::new(&provider, path.clone())
            .authorize_handoff(&request, move |gate, _| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(gate);
                    Ok(())
                }
            })
            .await
            .unwrap();

        assert_eq!(authority.provider_id, "br-recreated");
        assert_eq!(
            *gates.lock().unwrap(),
            ["identity_stamp", "preflight", "handoff"]
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
        assert_eq!(
            read_journal(&path).unwrap().unwrap().events.last(),
            Some(&LifecycleEvent::HandedOff)
        );
    }

    #[tokio::test]
    async fn cleanup_incomplete_retries_exact_id_after_restart() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let request = request();
        let creator = lifecycle(&provider, &temp);
        creator.ensure_owned(&request).await.unwrap();
        provider.0.lock().unwrap().delete_errors_remaining = 1;

        assert_eq!(
            creator.compensate(&request).await.unwrap_err().code,
            "workspace_branch_cleanup_incomplete"
        );
        let path = temp.path().join("branch-lifecycle.json");
        assert_eq!(
            read_journal(&path).unwrap().unwrap().events.last(),
            Some(&LifecycleEvent::CleanupIncomplete)
        );

        WorkspaceBranchLifecycle::new(&provider, path.clone())
            .compensate(&request)
            .await
            .unwrap();

        assert_eq!(
            provider.0.lock().unwrap().deletes,
            ["br-created", "br-created"]
        );
        assert!(read_journal(&path).unwrap().unwrap().owned.is_none());
    }

    #[tokio::test]
    async fn authorize_recovers_cleanup_incomplete_by_exact_id_before_handoff() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let request = request();
        let creator = lifecycle(&provider, &temp);
        creator.ensure_owned(&request).await.unwrap();
        provider.0.lock().unwrap().delete_errors_remaining = 1;
        assert_eq!(
            creator.compensate(&request).await.unwrap_err().code,
            "workspace_branch_cleanup_incomplete"
        );
        provider.0.lock().unwrap().create_result = Some(Ok(branch("br-recreated")));
        let path = temp.path().join("branch-lifecycle.json");

        let authority = WorkspaceBranchLifecycle::new(&provider, path.clone())
            .authorize_handoff(&request, |_, _| async { Ok(()) })
            .await
            .unwrap();

        assert_eq!(authority.provider_id, "br-recreated");
        assert_eq!(
            provider.0.lock().unwrap().deletes,
            ["br-created", "br-created"]
        );
        assert_eq!(
            read_journal(&path).unwrap().unwrap().events.last(),
            Some(&LifecycleEvent::HandedOff)
        );
    }

    #[tokio::test]
    async fn cleanup_started_without_durable_creator_authority_fails_closed() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let request = request();
        let lifecycle = lifecycle(&provider, &temp);
        lifecycle.ensure_owned(&request).await.unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let mut journal = read_journal(&path).unwrap().unwrap();
        journal.owned.as_mut().unwrap().provenance = LifecycleProvenance::AdoptedFromDurableBinding;
        journal.events.push(LifecycleEvent::CleanupStarted);
        write_journal(&path, &journal).unwrap();
        provider.0.lock().unwrap().observations.clear();

        assert_eq!(
            lifecycle.compensate(&request).await.unwrap_err().code,
            "workspace_branch_cleanup_incomplete"
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
    }

    #[tokio::test]
    async fn coordinator_reservation_prevents_delete_and_handoff_overlap() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let provider = Arc::new(FakeProvider::default());
        let creator = WorkspaceBranchLifecycle::new(provider.as_ref(), path.clone());
        creator.ensure_owned(&request()).await.unwrap();
        provider.0.lock().unwrap().observations = vec![observation("br-created")];

        let gate_entered = Arc::new(tokio::sync::Notify::new());
        let release_gate = Arc::new(tokio::sync::Notify::new());
        let gate_entered_for_task = gate_entered.clone();
        let release_gate_for_task = release_gate.clone();
        let request = request();
        let authorize = creator.authorize_handoff(&request, move |gate, _| {
            let gate_entered = gate_entered_for_task.clone();
            let release_gate = release_gate_for_task.clone();
            async move {
                if gate == "identity_stamp" {
                    gate_entered.notify_one();
                    release_gate.notified().await;
                }
                Ok(())
            }
        });
        let contender = WorkspaceBranchLifecycle::new(provider.as_ref(), path);
        let contend = async {
            gate_entered.notified().await;
            let error = contender.compensate(&request).await.unwrap_err();
            release_gate.notify_one();
            error
        };
        let (authorized, contention_error) = tokio::join!(authorize, contend);
        authorized.unwrap();
        assert_eq!(
            contention_error.code,
            "workspace_branch_identity_unverified"
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
    }

    #[tokio::test]
    async fn creator_gate_failure_cannot_race_an_adopter_handoff() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("branch-lifecycle.json");
        let provider = Arc::new(FakeProvider::default());
        let creator = WorkspaceBranchLifecycle::new(provider.as_ref(), path.clone());
        let adopter = WorkspaceBranchLifecycle::new(provider.as_ref(), path);
        let request = request();
        let gate_entered = Arc::new(tokio::sync::Notify::new());
        let release_gate = Arc::new(tokio::sync::Notify::new());
        let creator_entered = gate_entered.clone();
        let creator_release = release_gate.clone();
        let creator_authorize = creator.authorize_handoff(&request, move |gate, _| {
            let gate_entered = creator_entered.clone();
            let release_gate = creator_release.clone();
            async move {
                if gate == "identity_stamp" {
                    gate_entered.notify_one();
                    release_gate.notified().await;
                    return Err(create_error());
                }
                Ok(())
            }
        });
        let adopter_handoffs = Arc::new(Mutex::new(0));
        let captured_handoffs = adopter_handoffs.clone();
        let contender = async {
            gate_entered.notified().await;
            let result = adopter
                .authorize_handoff(&request, move |gate, _| {
                    let captured_handoffs = captured_handoffs.clone();
                    async move {
                        if gate == "handoff" {
                            *captured_handoffs.lock().unwrap() += 1;
                        }
                        Ok(())
                    }
                })
                .await;
            release_gate.notify_one();
            result
        };

        let (creator_result, adopter_result) = tokio::join!(creator_authorize, contender);

        assert_eq!(
            creator_result.unwrap_err().code,
            "workspace_branch_identity_unverified"
        );
        assert_eq!(
            adopter_result.unwrap_err().code,
            "workspace_branch_identity_unverified"
        );
        assert_eq!(*adopter_handoffs.lock().unwrap(), 0);
        assert_eq!(provider.0.lock().unwrap().deletes, ["br-created"]);
    }

    #[tokio::test]
    async fn two_coordinator_exact_match_reconciliation_never_grants_delete_authority() {
        let temp = TempDir::new().unwrap();
        let provider = FakeProvider::default();
        let creator = lifecycle(&provider, &temp);
        creator.ensure_owned(&request()).await.unwrap();
        let second = lifecycle(&provider, &temp);
        let authority = second.ensure_owned(&request()).await.unwrap();
        assert_eq!(
            authority.provenance,
            LifecycleProvenance::AdoptedFromDurableBinding
        );
        assert_eq!(
            second.compensate(&request()).await.unwrap_err().code,
            "workspace_branch_cleanup_incomplete"
        );
        assert!(provider.0.lock().unwrap().deletes.is_empty());
    }
}
