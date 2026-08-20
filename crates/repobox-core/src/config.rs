use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{ErrorKind, RepoboxError, Result};

// Re-exported so `repobox_core::config::WorkspaceConfig` resolves; the type
// itself lives in `crate::workspace` (ratified single owner).
pub use crate::workspace::WorkspaceConfig;

pub const CONFIG_FILE_NAME: &str = ".repobox.yml";
pub const CONFIG_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepoboxConfig {
    pub version: u32,
    pub project: ProjectConfig,
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
    #[serde(default)]
    pub data: DataConfig,
    #[serde(default)]
    pub agents: AgentConfig,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub git: GitConfig,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    #[serde(default = "default_base_branch")]
    pub base_branch: String,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            base_branch: default_base_branch(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "driver", rename_all = "snake_case")]
pub enum RuntimeConfig {
    Compose { compose: ComposeConfig },
    Native { native: NativeConfig },
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ComposeConfig {
    #[serde(default = "default_compose_files")]
    pub files: Vec<PathBuf>,
    #[serde(default)]
    pub profiles: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeConfig {
    pub command: Vec<String>,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default = "default_working_directory")]
    pub working_directory: PathBuf,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub kind: ServiceKind,
    #[serde(default)]
    pub primary: bool,
    pub local: LocalServiceConfig,
    pub remote: RemoteServiceConfig,
    #[serde(default)]
    pub bootstrap: BootstrapConfig,
    pub env: DatabaseEnvConfig,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceKind {
    Postgres,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalServiceConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose_service: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum RemoteServiceConfig {
    Planetscale {
        organization: String,
        database: String,
        #[serde(default = "default_base_branch")]
        base_branch: String,
        #[serde(default = "default_cluster_size")]
        cluster_size: String,
    },
    Xata {
        organization: String,
        project: String,
        #[serde(default = "default_xata_base_branch")]
        base_branch: String,
        #[serde(default = "default_xata_region")]
        region: String,
        #[serde(default = "default_xata_instance_type")]
        instance_type: String,
        #[serde(default = "default_xata_postgres_version")]
        postgres_version: String,
        #[serde(default = "default_xata_replicas")]
        replicas: u32,
    },
}

impl RemoteServiceConfig {
    pub fn provider_name(&self) -> &'static str {
        match self {
            Self::Planetscale { .. } => "planetscale",
            Self::Xata { .. } => "xata",
        }
    }

    pub fn organization(&self) -> &str {
        match self {
            Self::Planetscale { organization, .. } | Self::Xata { organization, .. } => {
                organization
            }
        }
    }

    pub fn database(&self) -> &str {
        match self {
            Self::Planetscale { database, .. } => database,
            Self::Xata { project, .. } => project,
        }
    }

    pub fn base_branch(&self) -> &str {
        match self {
            Self::Planetscale { base_branch, .. } | Self::Xata { base_branch, .. } => base_branch,
        }
    }

    pub fn cluster_size(&self) -> Option<&str> {
        match self {
            Self::Planetscale { cluster_size, .. } => Some(cluster_size),
            Self::Xata { .. } => None,
        }
    }

    pub fn planetscale(
        organization: impl Into<String>,
        database: impl Into<String>,
        base_branch: impl Into<String>,
        cluster_size: impl Into<String>,
    ) -> Self {
        Self::Planetscale {
            organization: organization.into(),
            database: database.into(),
            base_branch: base_branch.into(),
            cluster_size: cluster_size.into(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapConfig {
    #[serde(default)]
    pub mode: BootstrapMode,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BootstrapMode {
    #[default]
    Attach,
    Empty,
    Import,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseEnvConfig {
    pub pooled: String,
    pub direct: String,
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DataConfig {
    #[serde(default)]
    pub allow_copy: bool,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    #[serde(default = "default_true")]
    pub claude: bool,
    #[serde(default = "default_true")]
    pub codex: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            claude: true,
            codex: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_base_branch() -> String {
    "main".to_owned()
}

fn default_cluster_size() -> String {
    "auto-smallest".to_owned()
}

fn default_xata_base_branch() -> String {
    "preprod".to_owned()
}

fn default_xata_region() -> String {
    "us-west-2".to_owned()
}

fn default_xata_instance_type() -> String {
    "xata.small".to_owned()
}

fn default_xata_postgres_version() -> String {
    "18".to_owned()
}

fn default_xata_replicas() -> u32 {
    // Xata reports 0 read replicas for a standard single-instance branch, and
    // this value is asserted against the created branch rather than requested.
    0
}

fn default_compose_files() -> Vec<PathBuf> {
    vec![PathBuf::from("compose.yaml")]
}

fn default_working_directory() -> PathBuf {
    PathBuf::from(".")
}

impl RepoboxConfig {
    pub fn new_compose(name: impl Into<String>, files: Vec<PathBuf>) -> Self {
        Self {
            version: CONFIG_VERSION,
            project: ProjectConfig {
                id: Uuid::new_v4(),
                name: name.into(),
                git: GitConfig::default(),
            },
            runtime: RuntimeConfig::Compose {
                compose: ComposeConfig {
                    files,
                    profiles: vec![],
                },
            },
            services: BTreeMap::new(),
            data: DataConfig::default(),
            agents: AgentConfig::default(),
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|error| {
            RepoboxError::new(
                if error.kind() == std::io::ErrorKind::NotFound {
                    ErrorKind::NotFound
                } else {
                    ErrorKind::Runtime
                },
                "config_read_failed",
                format!("could not read {}: {error}", path.display()),
            )
            .with_suggestion("Run `repobox init` to create a project configuration.")
        })?;
        Self::from_yaml(&raw)
    }

    pub fn from_yaml(raw: &str) -> Result<Self> {
        let config: Self = serde_yaml_ng::from_str(raw).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Usage,
                "config_parse_failed",
                format!("invalid Repobox configuration: {error}"),
            )
            .with_suggestion("Run `repobox config validate .repobox.yml` for details.")
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn to_yaml(&self) -> Result<String> {
        serde_yaml_ng::to_string(self).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "config_serialize_failed",
                error.to_string(),
            )
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != CONFIG_VERSION {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "unsupported_config_version",
                format!(
                    "configuration version must be {CONFIG_VERSION} (got: {})",
                    self.version
                ),
            ));
        }
        if self.project.id.is_nil() {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "invalid_project_id",
                "project.id must be a non-nil UUID",
            ));
        }
        if self.project.name.trim().is_empty() {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "invalid_project_name",
                "project.name cannot be empty",
            ));
        }
        match &self.runtime {
            RuntimeConfig::Compose { compose } if compose.files.is_empty() => {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "missing_compose_file",
                    "runtime.compose.files must contain at least one path",
                ));
            }
            RuntimeConfig::Native { native } if native.command.is_empty() => {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "missing_native_command",
                    "runtime.native.command must contain at least one argv item",
                ));
            }
            RuntimeConfig::Compose { .. } | RuntimeConfig::Native { .. } => {}
        }
        let primary_count = self
            .services
            .values()
            .filter(|service| service.primary)
            .count();
        if primary_count > 1 {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "multiple_primary_databases",
                "at most one Postgres service may set primary: true",
            ));
        }

        let mut env_names = BTreeSet::new();
        let mut compose_services = BTreeSet::new();
        let compose_runtime = matches!(self.runtime, RuntimeConfig::Compose { .. });
        for (name, service) in &self.services {
            validate_name("service", name)?;
            match service.local.compose_service.as_deref() {
                Some(compose_service) if !compose_services.insert(compose_service) => {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "duplicate_compose_service",
                        format!("Compose service `{compose_service}` is mapped more than once"),
                    ));
                }
                None if compose_runtime => {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "compose_service_required",
                        format!(
                            "service `{name}` must set local.compose_service under the Compose runtime"
                        ),
                    )
                    .with_suggestion(format!(
                        "Set `services.{name}.local.compose_service` to its Docker Compose service name."
                    )));
                }
                Some(_) | None => {}
            }
            for env_name in [&service.env.pooled, &service.env.direct] {
                validate_env_name(env_name)?;
                if !env_names.insert(env_name.as_str()) {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "duplicate_environment_variable",
                        format!("environment variable `{env_name}` is assigned more than once"),
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn apply_merge_patch(&self, patch: &Value) -> Result<Self> {
        let mut value = serde_json::to_value(self).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "config_encode_failed",
                error.to_string(),
            )
        })?;
        json_patch::merge(&mut value, patch);
        let updated: Self = serde_json::from_value(value).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Usage,
                "config_patch_failed",
                format!("patched configuration is invalid: {error}"),
            )
        })?;
        updated.validate()?;
        Ok(updated)
    }

    pub fn json_schema() -> Value {
        serde_json::to_value(schema_for!(Self)).expect("RepoboxConfig schema is serializable")
    }
}

pub fn discover(start: &Path) -> Option<PathBuf> {
    let mut current = start;
    loop {
        let candidate = current.join(CONFIG_FILE_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        current = current.parent()?;
    }
}

fn validate_name(kind: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
    {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            format!("invalid_{kind}_name"),
            format!("{kind} name `{value}` must contain only letters, numbers, `_`, or `-`"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_env_name(value: &str) -> Result<()> {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "invalid_environment_variable",
            "environment variable names cannot be empty",
        ));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "invalid_environment_variable",
            format!("`{value}` is not a valid environment variable name"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> RepoboxConfig {
        let mut config = RepoboxConfig::new_compose("demo", vec![PathBuf::from("compose.yaml")]);
        config.services.insert(
            "db".to_owned(),
            ServiceConfig {
                kind: ServiceKind::Postgres,
                primary: true,
                local: LocalServiceConfig {
                    compose_service: Some("postgres".to_owned()),
                },
                remote: RemoteServiceConfig::Planetscale {
                    organization: "acme".to_owned(),
                    database: "demo".to_owned(),
                    base_branch: "main".to_owned(),
                    cluster_size: "auto-smallest".to_owned(),
                },
                bootstrap: BootstrapConfig::default(),
                env: DatabaseEnvConfig {
                    pooled: "DATABASE_URL".to_owned(),
                    direct: "DIRECT_DATABASE_URL".to_owned(),
                },
            },
        );
        config
    }

    #[test]
    fn planetscale_round_trips_yaml_unchanged() {
        let config = sample();
        let yaml = config.to_yaml().unwrap();
        assert_eq!(RepoboxConfig::from_yaml(&yaml).unwrap(), config);
        let remote = &config.services["db"].remote;
        assert_eq!(remote.provider_name(), "planetscale");
        assert_eq!(remote.organization(), "acme");
        assert_eq!(remote.database(), "demo");
        assert_eq!(remote.base_branch(), "main");
        assert_eq!(remote.cluster_size(), Some("auto-smallest"));
    }

    #[test]
    fn xata_remote_parses_with_defaults() {
        let yaml = r#"
version: 1
project:
  id: 018f2c9a-1234-7123-8123-123456789abc
  name: demo
runtime:
  driver: native
  native:
    command: ["true"]
services:
  db:
    kind: postgres
    primary: true
    local: {}
    remote:
      provider: xata
      organization: repobox-sandbox
      project: prj_demo
    env:
      pooled: DATABASE_URL
      direct: DIRECT_DATABASE_URL
"#;

        let config = RepoboxConfig::from_yaml(yaml).unwrap();
        let remote = &config.services["db"].remote;
        assert_eq!(remote.provider_name(), "xata");
        assert_eq!(remote.organization(), "repobox-sandbox");
        assert_eq!(remote.database(), "prj_demo");
        assert_eq!(remote.base_branch(), "preprod");
        assert_eq!(remote.cluster_size(), None);
        assert!(matches!(
            remote,
            RemoteServiceConfig::Xata {
                region,
                instance_type,
                postgres_version,
                replicas: 0,
                ..
            } if region == "us-west-2"
                && instance_type == "xata.small"
                && postgres_version == "18"
        ));
    }

    #[test]
    fn unknown_remote_provider_is_rejected() {
        let yaml = sample()
            .to_yaml()
            .unwrap()
            .replace("provider: planetscale", "provider: unknown");
        assert_eq!(
            RepoboxConfig::from_yaml(&yaml).unwrap_err().code,
            "config_parse_failed"
        );
    }

    #[test]
    fn merge_patch_is_validated() {
        let config = sample();
        let patch = serde_json::json!({"project": {"name": "renamed"}});
        let updated = config.apply_merge_patch(&patch).unwrap();
        assert_eq!(updated.project.name, "renamed");
    }

    #[test]
    fn duplicate_env_names_fail() {
        let mut config = sample();
        config.services.get_mut("db").unwrap().env.direct = "DATABASE_URL".to_owned();
        assert_eq!(
            config.validate().unwrap_err().code,
            "duplicate_environment_variable"
        );
    }

    #[test]
    fn compose_runtime_requires_compose_service() {
        let mut config = sample();
        config.services.get_mut("db").unwrap().local.compose_service = None;

        let error = config.validate().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "compose_service_required");
        assert!(error.suggestion.is_some());

        config.runtime = RuntimeConfig::Native {
            native: NativeConfig {
                command: vec!["true".to_owned()],
                interactive: false,
                working_directory: PathBuf::from("."),
            },
        };
        config.validate().unwrap();
    }
}
