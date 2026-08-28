//! Hosted Modal runtime: reserved `--hosted modal` selector and stub lifecycle.

mod lock;
mod record;
mod sidecar;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use repobox_core::Result;
use repobox_core::paths::RepoboxPaths;
use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeStatus};
use repobox_core::stack_errors::StackErrorCode;
use uuid::Uuid;

use lock::CheckoutLock;
use record::{delete_hosted_record, list_hosted_records};
use sidecar::{IDLE_TIMEOUT_SECONDS, TTL_SECONDS, invoke};

pub use lock::CheckoutLock as HostedCheckoutLock;
pub use record::{HostedRecord, record_path, write_hosted_record};

/// Exact `--hosted` token reserved as a whole-stack runtime selector.
pub const HOSTED_RUNTIME_TOKEN_MODAL: &str = "modal";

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
}

pub struct HostedLaunch {
    pub launch_id: String,
    pub record_path: PathBuf,
    pub record: HostedRecord,
}

impl ModalRuntime {
    pub fn for_workspace(
        checkout: PathBuf,
        workspace_id: Uuid,
        environment: impl Into<String>,
        paths: RepoboxPaths,
    ) -> Self {
        let environment = environment.into();
        Self {
            instance: format!("modal:{environment}"),
            checkout,
            workspace_id,
            environment,
            paths,
        }
    }

    pub fn has_records(&self) -> Result<bool> {
        Ok(!list_hosted_records(&self.paths, self.workspace_id, &self.environment)?.is_empty())
    }

    pub async fn launch_stub(&self) -> Result<HostedLaunch> {
        let lock = CheckoutLock::acquire(&self.paths, &self.checkout)?;
        self.create_reserved_sandbox().await.inspect_err(|_| {
            let _ = lock.release();
        })
    }

    pub async fn terminate_stub(&self) -> Result<Vec<String>> {
        let mut deleted = Vec::new();
        for (launch_id, path, record) in
            list_hosted_records(&self.paths, self.workspace_id, &self.environment)?
        {
            invoke(
                "terminate",
                &sidecar_request(&launch_id, &record, record.sandbox_id.clone()),
            )
            .await?;
            delete_hosted_record(&path)?;
            deleted.push(launch_id);
        }
        CheckoutLock::release_checkout(&self.paths, &self.checkout)?;
        Ok(deleted)
    }

    async fn create_reserved_sandbox(&self) -> Result<HostedLaunch> {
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
        if let Err(error) = invoke("reserve", &sidecar_request(&launch_id, &record, None)).await {
            let _ = delete_hosted_record(&path);
            return Err(error);
        }
        match invoke("create", &sidecar_request(&launch_id, &record, None)).await {
            Ok(created) => {
                let sandbox_id = created
                    .get("sandbox_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let Some(sandbox_id) = sandbox_id else {
                    if invoke("terminate", &sidecar_request(&launch_id, &record, None))
                        .await
                        .is_ok()
                    {
                        let _ = delete_hosted_record(&path);
                    }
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
                if let Err(error) = write_hosted_record(&path, &record) {
                    if invoke(
                        "terminate",
                        &sidecar_request(&launch_id, &record, record.sandbox_id.clone()),
                    )
                    .await
                    .is_ok()
                    {
                        let _ = delete_hosted_record(&path);
                    }
                    return Err(error);
                }
                Ok(HostedLaunch {
                    launch_id,
                    record_path: path,
                    record,
                })
            }
            Err(error) => {
                if invoke(
                    "terminate",
                    &sidecar_request(&launch_id, &record, record.sandbox_id.clone()),
                )
                .await
                .is_ok()
                {
                    let _ = delete_hosted_record(&path);
                }
                Err(error)
            }
        }
    }
}

fn sidecar_request(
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
    })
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

    async fn start(&self, _environment: &BTreeMap<String, String>, _detach: bool) -> Result<()> {
        self.launch_stub().await.map(|_| ())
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
    use super::{HostedRuntimeSelector, extract_hosted_runtime};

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
