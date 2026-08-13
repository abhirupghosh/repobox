use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Result;

#[derive(Clone, Debug, Default, Deserialize, JsonSchema, Serialize)]
pub struct RuntimeDetection {
    pub driver: String,
    pub files: Vec<PathBuf>,
    pub services: Vec<DetectedService>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct DetectedService {
    pub name: String,
    pub image: Option<String>,
    pub kind: DetectedServiceKind,
    pub dependencies: Vec<String>,
    pub environment: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectedServiceKind {
    Postgres,
    Other,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct RuntimeServiceStatus {
    pub name: String,
    pub state: String,
    pub health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct RuntimeStatus {
    pub running: bool,
    pub services: Vec<RuntimeServiceStatus>,
}

#[async_trait]
pub trait RuntimeDriver: Send + Sync {
    fn name(&self) -> &'static str;
    fn instance(&self) -> &str {
        self.name()
    }
    async fn detect(&self, repository: &Path) -> Result<RuntimeDetection>;
    async fn status(&self) -> Result<RuntimeStatus>;
    async fn start(&self, environment: &BTreeMap<String, String>, detach: bool) -> Result<()>;
    async fn stop(&self) -> Result<()>;
    async fn restart(&self, service: Option<&str>) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeDriver;

    #[async_trait]
    impl RuntimeDriver for FakeDriver {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn detect(&self, _repository: &Path) -> Result<RuntimeDetection> {
            Ok(RuntimeDetection::default())
        }

        async fn status(&self) -> Result<RuntimeStatus> {
            Ok(RuntimeStatus {
                running: false,
                services: Vec::new(),
            })
        }

        async fn start(
            &self,
            _environment: &BTreeMap<String, String>,
            _detach: bool,
        ) -> Result<()> {
            Ok(())
        }

        async fn stop(&self) -> Result<()> {
            Ok(())
        }

        async fn restart(&self, _service: Option<&str>) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn runtime_driver_is_object_safe_and_instance_is_source_compatible() {
        let driver: Box<dyn RuntimeDriver> = Box::new(FakeDriver);
        assert_eq!(driver.instance(), "fake");
    }

    #[test]
    fn runtime_service_instance_serialization_is_additive() {
        let without_instance = RuntimeServiceStatus {
            name: "api".to_owned(),
            state: "running".to_owned(),
            health: None,
            instance: None,
        };
        let without_instance = serde_json::to_value(without_instance).unwrap();
        assert!(without_instance.get("instance").is_none());

        let with_instance = RuntimeServiceStatus {
            name: "api".to_owned(),
            state: "running".to_owned(),
            health: None,
            instance: Some("rbx-example".to_owned()),
        };
        assert_eq!(
            serde_json::to_value(with_instance).unwrap()["instance"],
            "rbx-example"
        );
    }
}
