//! Hosted Modal runtime: reserved `--hosted modal` selector and stub lifecycle.

mod allowlist;
mod lock;
mod ready;
mod record;
mod sidecar;
mod supervisor;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use repobox_core::Result;
use repobox_core::paths::RepoboxPaths;
use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeStatus};
use repobox_core::stack_errors::StackErrorCode;
use uuid::Uuid;

use allowlist::HostedSecretFile;
use lock::CheckoutLock;
use record::{delete_hosted_record, list_hosted_records};
use sidecar::{IDLE_TIMEOUT_SECONDS, TTL_SECONDS, invoke, invoke_with_secret_file};

// `write_hosted_secret_file` is deliberately **not** re-exported: it accepts
// the launcher-owned control names, so "a vault name can never be a control
// name" would stop being an invariant the moment a second producer could call
// it. `HostedSecretFile::write` is the only way in, and `compose_sandbox_env`
// is the only producer of what it writes.
pub use allowlist::{
    SECRET_ALLOWLIST, SECRET_FILE_ENV, compose_sandbox_env, hosted_frontend_root,
    hosted_secret_directory, insert_database_url, overlay_secret_allowlist, refuse_frontend_npmrc,
    refuse_npmrc_tree, sweep_orphaned_hosted_secret_files,
};
pub use lock::CheckoutLock as HostedCheckoutLock;
pub use ready::{
    DEFAULT_READY_BUDGET_SECONDS, GATEWAY_HEALTH_PATH, MINIO_HEALTH_PATH, ReadinessProbe,
    ReadyBudget, ReadyLeg, binding_health, class_is_ready, gate_skipped_by_environment, health_url,
    observe_readiness, readiness_from_class, status_probe_enabled, wait_until_ready,
};
pub use record::{HostedRecord, mark_hosted_record_ready, record_path, write_hosted_record};
pub use supervisor::{
    DevLoginSecretSource, SUPERVISOR_CONTROL_NAMES, SUPERVISOR_DATA_MODE_SEED,
    SUPERVISOR_DB_POSTGRES, SUPERVISOR_DB_XATA, SUPERVISOR_GENERATED_NAMES, SUPERVISOR_STACK_FULL,
    SupervisorContract, is_supervisor_control, is_supervisor_generated, supervisor_control_env,
};

/// Exact `--hosted` token reserved as a whole-stack runtime selector.
pub const HOSTED_RUNTIME_TOKEN_MODAL: &str = "modal";
/// Certified supervisor entrypoint, mapped to `/workspace/start.sh` in the image.
pub const HOSTED_START_SCRIPT: &str = "scripts/modal_neura_start.sh";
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

    pub fn has_records(&self) -> Result<bool> {
        Ok(!list_hosted_records(&self.paths, self.workspace_id, &self.environment)?.is_empty())
    }

    /// Every hosted launch record for this workspace and environment, newest
    /// launch first. This is the durable fact the read surfaces answer from:
    /// the hosted path never writes `stack/state.json`, so `status`, `url`,
    /// and `list` would otherwise deny a live sandbox exists.
    pub fn records(&self) -> Result<Vec<HostedRecord>> {
        let mut records = list_hosted_records(&self.paths, self.workspace_id, &self.environment)?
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
        let lock = CheckoutLock::acquire(&self.paths, &self.checkout)?;
        match self.create_reserved_sandbox(secrets).await {
            Ok(launch) => Ok(launch),
            Err(error) => {
                if self.has_records().ok() == Some(false) {
                    let _ = lock.release();
                }
                Err(error)
            }
        }
    }

    pub async fn terminate_stub(&self) -> Result<Vec<String>> {
        let mut deleted = Vec::new();
        for (launch_id, path, record) in
            list_hosted_records(&self.paths, self.workspace_id, &self.environment)?
        {
            let response = invoke(
                "terminate",
                &sidecar_request(self, &launch_id, &record, record.sandbox_id.clone()),
            )
            .await?;
            if !terminate_response_proves_identity(&response) {
                return Err(StackErrorCode::HostedSdkUnavailable.error(
                    "hosted Modal terminate did not prove a sandbox_id; the record was kept",
                ));
            }
            delete_hosted_record(&path)?;
            deleted.push(launch_id);
        }
        CheckoutLock::release_checkout(&self.paths, &self.checkout)?;
        Ok(deleted)
    }

    async fn create_reserved_sandbox(
        &self,
        secrets: Option<&BTreeMap<String, String>>,
    ) -> Result<HostedLaunch> {
        let launch_id = Uuid::new_v4().to_string();
        let sandbox_name = format!("rbx-{launch_id}");
        let mut record =
            HostedRecord::reservation(&sandbox_name, self.workspace_id, &self.environment);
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
            Some(secrets) => match HostedSecretFile::write(&self.paths, &launch_id, secrets) {
                Ok(file) => Some(file),
                Err(error) => {
                    let _ = delete_hosted_record(&path);
                    return Err(error);
                }
            },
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
        return Err(StackErrorCode::HostedSdkUnavailable
            .error("hosted Modal terminate did not prove a sandbox_id; the record was kept"));
    }
    delete_hosted_record(path)
}

fn terminate_response_proves_identity(response: &serde_json::Value) -> bool {
    response
        .get("sandbox_id")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.is_empty())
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

    async fn restart(&self, _service: Option<&str>) -> Result<()> {
        Err(StackErrorCode::ProviderOperationUnsupported
            .error("hosted Modal restart is not implemented in this increment"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HostedRuntimeSelector, extract_hosted_runtime, https_without_query, persist_create_tunnels,
        terminate_response_proves_identity,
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
        let mut record = HostedRecord::reservation("rbx-test", Uuid::nil(), "feature/modal");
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
