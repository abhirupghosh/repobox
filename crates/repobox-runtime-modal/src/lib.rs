//! Hosted Modal runtime selector and PR1 skeleton `RuntimeDriver`.
//!
//! Launch, records, sidecar, and bake land in later PRs. This crate only
//! intercepts the reserved `--hosted modal` token and exposes an empty driver.

use std::collections::BTreeMap;
use std::path::Path;

use async_trait::async_trait;
use repobox_core::Result;
use repobox_core::runtime::{RuntimeDetection, RuntimeDriver, RuntimeStatus};
use repobox_core::stack_errors::StackErrorCode;

/// Exact `--hosted` token reserved as a whole-stack runtime selector.
pub const HOSTED_RUNTIME_TOKEN_MODAL: &str = "modal";

/// Reserved runtime selector intercepted after clap parse.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostedRuntimeSelector {
    Modal,
}

/// Strip every exact `modal` token from `--hosted` values.
///
/// Remaining values are binding names. This function does not validate them.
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

fn hosted_launch_is_pr2() -> repobox_core::RepoboxError {
    StackErrorCode::ProviderOperationUnsupported
        .error("Modal sandbox launch is not implemented in PR1; start/stop land in PR2")
}

/// Whole-stack Modal runtime. Create/terminate are PR2.
pub struct ModalRuntime {
    instance: String,
}

impl ModalRuntime {
    pub fn new(instance: impl Into<String>) -> Self {
        Self {
            instance: instance.into(),
        }
    }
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
            running: false,
            services: Vec::new(),
        })
    }

    async fn start(&self, _environment: &BTreeMap<String, String>, _detach: bool) -> Result<()> {
        Err(hosted_launch_is_pr2())
    }

    async fn stop(&self) -> Result<()> {
        Err(hosted_launch_is_pr2())
    }

    async fn restart(&self, _service: Option<&str>) -> Result<()> {
        Err(hosted_launch_is_pr2())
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
