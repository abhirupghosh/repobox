//! Strict parsing, validation, and discovery for the `repobox.workspace.yml`
//! manifest.
//!
//! The manifest describes a multi-member sandboxed stack: which repositories
//! participate, how their code services bind to shared or local endpoints, and
//! how stateful dependencies are mixed. This module owns the durable manifest
//! surface only — it deliberately does **not** perform mode resolution, guard
//! evaluation, template expansion, or secret fetching (those live in P1B).
//!
//! Every struct uses `serde(deny_unknown_fields)` so an unexpected key is a
//! hard error rather than a silently ignored typo, and [`WorkspaceConfig::validate`]
//! emits stable [`ErrorKind::Usage`] codes so agents can branch on them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::config::{self, GitConfig, RemoteServiceConfig};
use crate::runtime_selector::RuntimeSelector;
use crate::stack_errors::StackErrorCode;
use crate::{ErrorKind, RepoboxError, Result};

/// Committed manifest file name, discovered by walking up from the cwd.
pub const WORKSPACE_FILE_NAME: &str = "repobox.workspace.yml";
/// The only supported manifest schema version.
pub const WORKSPACE_VERSION: u32 = 1;
const INFISICAL_WRAPPER_CONTROL_NAME: &str = "INFISICAL_VAULT_FILE_PASSPHRASE";

/// Whether `name` is a bare environment-variable name.
///
/// The Compose generator and the manifest validator share this rule, so a
/// manifest can never declare a name the generated project would then refuse.
pub fn valid_environment_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Whether `name` configures the container runtime's *client* rather than a
/// container.
///
/// A local state's declared inputs become part of the environment of the
/// `docker compose` process, which is how a bare name in the generated file
/// resolves to a value. The Docker CLI reads its own configuration from that
/// same environment first, so such a name never reaches a container: it retargets
/// the command Repobox is running.
///
/// This is matched by prefix rather than against a list of today's names. Docker
/// and Compose add control variables routinely, and a frozen list would silently
/// stop covering them while still looking like a guard. Nothing legitimate is
/// lost: a container that genuinely wants `DOCKER_HOST` cannot be served by this
/// field anyway, because one process environment is shared by the client and
/// every service in the project.
pub fn is_container_runtime_control_name(name: &str) -> bool {
    name.starts_with("DOCKER_") || name.starts_with("COMPOSE_")
}

/// Top-level `repobox.workspace.yml` document.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    pub version: u32,
    pub workspace: WorkspaceIdentity,
    pub members: Vec<MemberConfig>,
    pub data: WorkspaceDataConfig,
    pub bindings: BTreeMap<String, BindingConfig>,
    pub state: BTreeMap<String, StateBindingConfig>,
    pub secrets: SecretsConfig,
    /// Optional identity-stamp runner: which member and locked uv package
    /// execute branch identity checks. Omitted on workspaces that never stamp,
    /// and on Neura manifests that still rely on the stamp-time compatibility
    /// path. Not a parse-time default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp_runner: Option<StampRunnerConfig>,
    /// Optional whole-stack runtime default (ADR 0002 §4). Omitted on every
    /// manifest that has never named one, and absent means `local`: a bare
    /// `repobox stack up` in an unconfigured checkout must not reach for a
    /// cloud provider, so this is a manifest key rather than a compiled-in
    /// default. `--runtime` on argv always wins over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<WorkspaceRuntimeConfig>,
}

/// The manifest's runtime block. `default` is the only key, and it is required
/// when the block is present: a `runtime:` mapping that names nothing is a
/// typo, not a default, and `deny_unknown_fields` says so.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRuntimeConfig {
    pub default: RuntimeSelector,
}

/// Member and locked uv package used to run identity stamps.
///
/// Both fields are required when the block is present. Path confinement and
/// `uv.lock` package proof happen at stamp time, not during parse.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StampRunnerConfig {
    pub member: String,
    pub package: String,
}

impl StampRunnerConfig {
    /// Compatibility member name reconstructed only in stamp.rs locals when
    /// `stamp_runner` is omitted. Never written back onto [`WorkspaceConfig`].
    pub const IMPLICIT_MEMBER: &'static str = "backend";
    /// Compatibility uv `--package` reconstructed only in stamp.rs locals when
    /// `stamp_runner` is omitted. Never written back onto [`WorkspaceConfig`].
    pub const IMPLICIT_PACKAGE: &'static str = "neura-api";
}

/// Stable identity that namespaces all durable local state for the workspace.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceIdentity {
    pub id: Uuid,
    pub name: String,
}

/// One repository participating in the workspace.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemberConfig {
    pub name: String,
    pub repo: String,
    pub path: PathBuf,
    #[serde(default)]
    pub git: GitConfig,
}

/// Workspace-wide data defaults.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDataConfig {
    pub base_environment: String,
}

/// A code service binding (for example `api`, `worker`, or `web`).
///
/// `publishes` inverts the wiring: a service declares the environment variables
/// by which *others* reach it, so adding a member never requires editing an
/// edge list.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BindingConfig {
    pub member: String,
    pub role: BindingRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<SharedEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalRecipe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageBindingConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumes: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub publishes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValueConfig>,
}

/// The role a binding plays, which drives role-derived guards downstream.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingRole {
    Http,
    QueueConsumer,
}

/// The shared (deployed) endpoint a binding points at when not run locally.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SharedEndpoint {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
}

/// How to run a binding locally.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalRecipe {
    pub exec: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
}

/// Published image a code binding may run instead of building from source.
///
/// An explicit `digest` wins over `tag`. Validation refuses a block that
/// names neither, so image mode can never resolve to a floating unpinned
/// reference.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageBindingConfig {
    pub registry: String,
    pub repository: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl ImageBindingConfig {
    /// Reject an image block that cannot produce a digest-pinned reference.
    pub fn validate(&self, binding_name: &str) -> Result<()> {
        if self.registry.trim().is_empty() || self.repository.trim().is_empty() {
            return Err(incomplete_image_reference(format!(
                "binding `{binding_name}` image block requires a non-empty registry and repository"
            )));
        }
        if optional_text(self.tag.as_ref()).is_none()
            && optional_text(self.digest.as_ref()).is_none()
        {
            return Err(incomplete_image_reference(format!(
                "binding `{binding_name}` image block requires a tag or digest"
            )));
        }
        Ok(())
    }
}

fn optional_text(value: Option<&String>) -> Option<&str> {
    value
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Normalize a digest to the `sha256:` prefixed form used on the wire.
pub fn normalize_image_digest(digest: &str) -> String {
    let digest = digest.trim();
    if digest.starts_with("sha256:") {
        digest.to_owned()
    } else {
        format!("sha256:{digest}")
    }
}

fn incomplete_image_reference(message: impl Into<String>) -> RepoboxError {
    StackErrorCode::ImageReferenceIncomplete.error(message)
}

/// A single environment variable produced by a binding's `env` block.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EnvValueConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated: Option<GeneratedSecretConfig>,
    /// Marks a value baked in at build time (compiled into a bundle or a
    /// Docker `ARG`), so restarting with a new value silently has no effect.
    #[serde(default)]
    pub build_arg: bool,
}

/// A deterministically generated secret value.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedSecretConfig {
    #[serde(default)]
    pub stable_per_environment: bool,
    pub bytes: u32,
}

/// A stateful dependency binding (for example `postgres`, `redis`, or `blob`).
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateBindingConfig {
    pub default_mode: BindingMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<StateSharedConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<StateBranchConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<StateLocalConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off: Option<StateOffConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, StateEnvBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_env: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preflight: Vec<String>,
}

/// The shared-mode configuration for a stateful dependency.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateSharedConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// The branch-mode configuration for a stateful dependency.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateBranchConfig {
    pub provider: String,
    pub organization: String,
    pub project: String,
    pub base_branch: String,
    pub region: String,
    pub instance_type: String,
    pub postgres_version: String,
    pub replicas: u32,
    pub runtime_role: String,
}

impl StateBranchConfig {
    /// Validate the intentionally narrow workspace branch descriptor before
    /// any credential or provider boundary is reached.
    pub fn validate_xata(&self) -> Result<()> {
        if self.provider != "xata" {
            return Err(invalid_workspace_xata(
                "workspace branch provider must be exactly `xata`",
            ));
        }
        for (field, value) in [
            ("organization", self.organization.as_str()),
            ("project", self.project.as_str()),
            ("base_branch", self.base_branch.as_str()),
            ("region", self.region.as_str()),
            ("instance_type", self.instance_type.as_str()),
            ("postgres_version", self.postgres_version.as_str()),
        ] {
            if value.is_empty()
                || value.trim() != value
                || value.bytes().any(|byte| byte.is_ascii_control())
                || value.contains("://")
                || value.contains(['@', '?', '#'])
            {
                return Err(invalid_workspace_xata(format!(
                    "workspace branch `{field}` must be non-empty, trimmed, and printable"
                )));
            }
        }
        if self.runtime_role != "pepper_app" {
            return Err(invalid_workspace_xata(
                "workspace branch runtime_role must be exactly `pepper_app`",
            ));
        }
        // Xata's branch `configuration.replicas` counts read replicas beyond the
        // primary, so a healthy single-instance branch reports 0. Refusing 0 here
        // left no declarable value that a created branch could ever match.
        if u8::try_from(self.replicas).is_err() {
            return Err(invalid_workspace_xata(
                "workspace branch replicas must be between 0 and 255",
            ));
        }
        Ok(())
    }

    /// Refuse a derived sandbox target that aliases a protected or configured
    /// source branch. A configured `preprod` source is valid; only the target
    /// is protected by this check.
    pub fn validate_target(&self, target: &str) -> Result<()> {
        self.validate_xata()?;
        if target.is_empty()
            || ["preprod", "main", "prod", self.base_branch.as_str()]
                .iter()
                .any(|protected| target.eq_ignore_ascii_case(protected))
        {
            return Err(invalid_workspace_xata(
                "derived workspace branch target aliases a protected or configured base",
            ));
        }
        Ok(())
    }

    /// Map the committed secret-free descriptor onto the existing provider
    /// configuration shape. The API key remains a later environment boundary.
    pub fn xata_remote(&self) -> Result<RemoteServiceConfig> {
        self.validate_xata()?;
        Ok(RemoteServiceConfig::Xata {
            organization: self.organization.clone(),
            project: self.project.clone(),
            base_branch: self.base_branch.clone(),
            region: self.region.clone(),
            instance_type: self.instance_type.clone(),
            postgres_version: self.postgres_version.clone(),
            replicas: self.replicas,
        })
    }
}

fn invalid_workspace_xata(message: impl Into<String>) -> RepoboxError {
    StackErrorCode::WorkspaceBranchXataInvalid.error(message)
}

/// The local-container configuration for a stateful dependency.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateLocalConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Literal container inputs this image needs to boot, keyed by bare
    /// environment-variable name.
    ///
    /// These are not application secrets and never come from the secret
    /// bundle: they configure a throwaway container published on loopback,
    /// and the value is the same for every developer who runs this manifest.
    /// The generated Compose file carries only the names; the values reach
    /// the container through Compose's own process environment, so no value
    /// is ever written to disk.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
    /// How this image reports that it is ready to serve, not merely running.
    ///
    /// Declaring one makes `stack up` wait for *healthy* instead of *started*.
    /// Repobox never supplies a default: a readiness command is knowledge about
    /// the image, and the manifest is where image knowledge belongs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<StateLocalHealthcheck>,
}

/// A container healthcheck, declared per local state and passed through to
/// Compose.
///
/// Durations are whole seconds rather than Compose's Go duration strings so an
/// unparsable value is a manifest error the resolver reports, never a Compose
/// parse failure discovered at start. Every field except `test` is optional and
/// falls through to Compose's own default when omitted.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateLocalHealthcheck {
    /// Compose's `test` argv, which must start with `CMD` or `CMD-SHELL`.
    pub test: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_period_seconds: Option<u32>,
}

impl StateLocalHealthcheck {
    /// Refuse a healthcheck Compose would accept syntactically but that could
    /// never report healthy, and one whose durations are degenerate.
    pub fn validate(&self, binding_name: &str) -> Result<()> {
        let invalid = |message: String| StackErrorCode::WorkspaceManifestInvalid.error(message);
        match self.test.first().map(String::as_str) {
            Some("CMD" | "CMD-SHELL") => {}
            _ => {
                return Err(invalid(format!(
                    "local state binding `{binding_name}` healthcheck test must start with CMD or CMD-SHELL"
                )));
            }
        }
        if self.test.len() < 2 || self.test[1..].iter().any(|part| part.trim().is_empty()) {
            return Err(invalid(format!(
                "local state binding `{binding_name}` healthcheck test needs a non-empty command after CMD or CMD-SHELL"
            )));
        }
        for (field, value) in [
            ("interval_seconds", self.interval_seconds),
            ("timeout_seconds", self.timeout_seconds),
            ("retries", self.retries),
            ("start_period_seconds", self.start_period_seconds),
        ] {
            if value == Some(0) {
                return Err(invalid(format!(
                    "local state binding `{binding_name}` healthcheck `{field}` must be greater than zero"
                )));
            }
        }
        Ok(())
    }
}

/// The off-mode configuration for a stateful dependency.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateOffConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_override: Option<TierOverride>,
}

/// A tier rewrite applied when a stateful dependency is switched off.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TierOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
}

/// How a single environment variable maps onto a stateful dependency.
///
/// Accepts either the shorthand string form (`REDIS_URL: url`) or the detailed
/// map form (`ALEMBIC_DATABASE_URL: { direct: true, refuse_when_shared: true }`).
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum StateEnvBinding {
    Shorthand(String),
    Detailed(StateEnvBindingDetail),
}

/// The detailed map form of a [`StateEnvBinding`].
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateEnvBindingDetail {
    #[serde(default)]
    pub direct: bool,
    #[serde(default)]
    pub refuse_when_shared: bool,
}

/// The five-valued service-mixing axis. Legality depends on the service kind:
/// stateful dependencies accept `shared | branch | local | off`.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingMode {
    Shared,
    Local,
    Branch,
    Hosted,
    Off,
}

/// The workspace secrets block: where to fetch from and what to override.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsConfig {
    pub source: SecretSource,
    pub paths: SecretPaths,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_stable: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, String>,
    /// Secrets the backend and frontend bundles are allowed to disagree on,
    /// mapped to the member whose processes receive the *frontend* bundle's
    /// copy.  Every other member keeps the backend copy, so a divergent name
    /// never resolves to one shared value.  Names absent from this map still
    /// fail closed on any disagreement.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bundle_divergence: BTreeMap<String, String>,
}

/// The secret store a workspace pulls from.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretSource {
    Infisical,
    Railway,
}

/// Per-member paths within the secret store.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SecretPaths {
    /// Backend bundle paths.  Schema-v1 readers also accept the historical
    /// scalar form, but serialization is deliberately canonical: a strict,
    /// ordered descriptor list.
    pub backend: BackendSecretPaths,
    pub frontend: String,
    pub tooling: String,
}

/// Canonical ordered backend-secret-path configuration.
///
/// The custom deserializer accepts only the legacy scalar string or the
/// canonical vector.  In particular it never deserializes through an
/// arbitrary YAML value, which would let malformed map/scalar shapes evade
/// the descriptor's strict schema.
#[derive(Clone, Debug, JsonSchema, PartialEq, Serialize)]
#[serde(transparent)]
#[schemars(with = "BackendSecretPathsSchema")]
pub struct BackendSecretPaths(Vec<BackendSecretPath>);

/// Schema-only mirror of the intentionally narrow compatibility reader.
/// Runtime serialization remains canonical-array-only.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[schemars(untagged)]
enum BackendSecretPathsSchema {
    LegacyScalar(String),
    Canonical(Vec<BackendSecretPath>),
}

impl BackendSecretPaths {
    pub fn descriptors(&self) -> &[BackendSecretPath] {
        &self.0
    }

    /// One Infisical path with no required keys or overrides.
    pub fn single(path: impl Into<String>) -> Self {
        Self(vec![BackendSecretPath {
            path: path.into(),
            required_keys: Vec::new(),
            allow_overrides: Vec::new(),
        }])
    }
}

impl<'de> Deserialize<'de> for BackendSecretPaths {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            LegacyScalar(String),
            Canonical(Vec<BackendSecretPath>),
        }

        match Input::deserialize(deserializer)? {
            Input::LegacyScalar(path) => Ok(Self(vec![BackendSecretPath {
                path,
                required_keys: Vec::new(),
                allow_overrides: Vec::new(),
            }])),
            Input::Canonical(paths) => Ok(Self(paths)),
        }
    }
}

/// One strict Infisical backend source in declaration order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BackendSecretPath {
    pub path: String,
    pub required_keys: Vec<String>,
    pub allow_overrides: Vec<String>,
}

impl WorkspaceConfig {
    /// Read and parse a manifest from `path`, then validate it.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|error| {
            RepoboxError::new(
                if error.kind() == std::io::ErrorKind::NotFound {
                    ErrorKind::NotFound
                } else {
                    ErrorKind::Runtime
                },
                "workspace_read_failed",
                format!("could not read {}: {error}", path.display()),
            )
            .with_suggestion(format!(
                "Ensure a {WORKSPACE_FILE_NAME} exists at the workspace root."
            ))
        })?;
        Self::from_yaml(&raw)
    }

    /// Parse a manifest from a YAML string, then validate it.
    pub fn from_yaml(raw: &str) -> Result<Self> {
        let config: Self = serde_yaml_ng::from_str(raw).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Usage,
                "workspace_parse_failed",
                format!("invalid workspace manifest: {error}"),
            )
            .with_suggestion(format!(
                "Run `repobox config validate {WORKSPACE_FILE_NAME}` for details."
            ))
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Serialize the manifest back to YAML.
    pub fn to_yaml(&self) -> Result<String> {
        serde_yaml_ng::to_string(self).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "workspace_serialize_failed",
                error.to_string(),
            )
        })
    }

    /// The schemars-generated JSON Schema for the manifest.
    pub fn json_schema() -> Value {
        serde_json::to_value(schema_for!(Self)).expect("WorkspaceConfig schema is serializable")
    }

    /// Enforce cross-field invariants with stable [`ErrorKind::Usage`] codes.
    pub fn validate(&self) -> Result<()> {
        if self.version != WORKSPACE_VERSION {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "unsupported_workspace_version",
                format!(
                    "workspace manifest version must be {WORKSPACE_VERSION} (got: {})",
                    self.version
                ),
            )
            .with_suggestion(format!(
                "Set `version: {WORKSPACE_VERSION}` at the top of {WORKSPACE_FILE_NAME}."
            )));
        }
        if self.workspace.id.is_nil() {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "invalid_workspace_id",
                "workspace.id must be a non-nil UUID",
            )
            .with_suggestion("Generate a UUID (for example with `uuidgen`) for workspace.id."));
        }
        if self.workspace.name.trim().is_empty() {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "invalid_workspace_name",
                "workspace.name cannot be empty",
            )
            .with_suggestion("Give the workspace a short, non-empty name."));
        }

        let mut member_names: BTreeSet<&str> = BTreeSet::new();
        for member in &self.members {
            if !member_names.insert(member.name.as_str()) {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "duplicate_workspace_member",
                    format!("member name `{}` is declared more than once", member.name),
                )
                .with_suggestion(
                    "Give each member a unique name; name-based resolution must be unambiguous.",
                ));
            }
        }
        if let Some(runner) = &self.stamp_runner {
            validate_stamp_runner(runner, &member_names)?;
        }
        let binding_names: BTreeSet<&str> = self.bindings.keys().map(String::as_str).collect();
        if let Some(name) = self
            .state
            .keys()
            .find(|name| binding_names.contains(name.as_str()))
        {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "duplicate_workspace_binding",
                format!("binding name `{name}` is declared in both bindings and state"),
            )
            .with_suggestion(
                "Rename one entry so every binding name is unique across bindings and state.",
            ));
        }
        let known_binding_names = binding_names
            .iter()
            .copied()
            .chain(self.state.keys().map(String::as_str))
            .collect::<BTreeSet<_>>();

        let mut published_env: BTreeSet<&str> = BTreeSet::new();
        for (name, binding) in &self.bindings {
            if !member_names.contains(binding.member.as_str()) {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "unknown_workspace_member",
                    format!(
                        "binding `{name}` references unknown member `{}`",
                        binding.member
                    ),
                )
                .with_suggestion(
                    "Add the member to members[] or correct the binding's member field.",
                ));
            }
            for consumed in &binding.consumes {
                if !known_binding_names.contains(consumed.as_str()) {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "unknown_binding_reference",
                        format!("binding `{name}` consumes unknown binding `{consumed}`"),
                    )
                    .with_suggestion("Reference an existing binding name in consumes[]."));
                }
            }
            for env_name in binding.publishes.keys() {
                config::validate_env_name(env_name)?;
                if !published_env.insert(env_name.as_str()) {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "duplicate_workspace_env",
                        format!(
                            "environment variable `{env_name}` is published by more than one binding"
                        ),
                    )
                    .with_suggestion("Publish each environment variable from exactly one binding."));
                }
            }
            if let Some(image) = &binding.image {
                image.validate(name)?;
            }
            for (env_name, value) in &binding.env {
                config::validate_env_name(env_name)?;
                if value.value.is_some() && value.generated.is_some() {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "conflicting_env_value",
                        format!(
                            "binding `{name}` env `{env_name}` sets both `value` and `generated`"
                        ),
                    )
                    .with_suggestion(
                        "Give an env entry at most one value source: `value` or `generated`.",
                    ));
                }
            }
        }

        for (name, service) in &self.state {
            if service.default_mode == BindingMode::Hosted {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "illegal_binding_mode",
                    format!("state service `{name}` cannot use mode `hosted`"),
                )
                .with_suggestion("Stateful services accept shared, branch, local, or off."));
            }
            for consumed in &service.consumes {
                if !known_binding_names.contains(consumed.as_str()) {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "unknown_binding_reference",
                        format!("state binding `{name}` consumes unknown binding `{consumed}`"),
                    )
                    .with_suggestion("Reference an existing binding name in consumes[]."));
                }
            }
            if let Some(branch) = &service.branch {
                branch.validate_xata()?;
            }
            for env_name in service.env.keys() {
                config::validate_env_name(env_name)?;
            }
        }
        validate_backend_secret_paths(&self.secrets)?;
        validate_bundle_divergence(&self.secrets, &self.members)?;
        Ok(())
    }
}

fn validate_stamp_runner(runner: &StampRunnerConfig, member_names: &BTreeSet<&str>) -> Result<()> {
    if runner.member.trim().is_empty() || runner.member.trim() != runner.member {
        return Err(invalid_stamp_runner("stamp_runner.member cannot be empty"));
    }
    if !member_names.contains(runner.member.as_str()) {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "unknown_member_reference",
            format!("stamp_runner names unknown member `{}`", runner.member),
        )
        .with_suggestion("Reference a member declared in members[] by name."));
    }
    if !valid_stamp_package_name(&runner.package) {
        return Err(invalid_stamp_runner(
            "stamp_runner.package must be a single argv-safe distribution name",
        ));
    }
    Ok(())
}

fn valid_stamp_package_name(package: &str) -> bool {
    if package.is_empty() || package.trim() != package {
        return false;
    }
    if matches!(package, "." | "..") || package.starts_with('-') {
        return false;
    }
    !package.contains(['/', '\\'])
        && !package.contains('\0')
        && !package
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

fn invalid_stamp_runner(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(ErrorKind::Usage, "invalid_stamp_runner", message.into())
        .with_suggestion(
            "Set stamp_runner.member to a declared members[] name and stamp_runner.package to the locked uv package, without path separators or a leading dash.",
        )
}

/// A divergent secret is handed to exactly one member, so the member has to
/// exist: a typo would otherwise resolve to "nobody", silently leaving that
/// member on the backend copy — the same wrong-key outcome the allow-list is
/// there to prevent.
fn validate_bundle_divergence(secrets: &SecretsConfig, members: &[MemberConfig]) -> Result<()> {
    if secrets.bundle_divergence.is_empty() {
        return Ok(());
    }
    let names = secrets
        .bundle_divergence
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    validate_secret_key_list(&names, "bundle_divergence")?;
    if names
        .iter()
        .any(|name| name == INFISICAL_WRAPPER_CONTROL_NAME)
    {
        return Err(invalid_backend_secret_path(
            "a reserved secret-source control variable cannot be declared in workspace secrets",
        ));
    }
    if secrets.source == SecretSource::Railway {
        return Err(invalid_backend_secret_path(
            "bundle_divergence requires the Infisical secret source",
        ));
    }
    for (name, member) in &secrets.bundle_divergence {
        if !members.iter().any(|declared| &declared.name == member) {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "unknown_member_reference",
                format!("secrets.bundle_divergence `{name}` names unknown member `{member}`"),
            )
            .with_suggestion("Reference a member declared in members[] by name."));
        }
    }
    Ok(())
}

fn validate_backend_secret_paths(secrets: &SecretsConfig) -> Result<()> {
    let paths = secrets.paths.backend.descriptors();
    if paths.is_empty() {
        return Err(invalid_backend_secret_path(
            "backend secret paths must contain at least one descriptor",
        ));
    }
    if secrets
        .overrides
        .contains_key(INFISICAL_WRAPPER_CONTROL_NAME)
        || secrets
            .generated_stable
            .iter()
            .any(|name| name == INFISICAL_WRAPPER_CONTROL_NAME)
        || paths.iter().any(|descriptor| {
            descriptor
                .required_keys
                .iter()
                .chain(&descriptor.allow_overrides)
                .any(|name| name == INFISICAL_WRAPPER_CONTROL_NAME)
        })
    {
        return Err(invalid_backend_secret_path(
            "a reserved secret-source control variable cannot be declared in workspace secrets",
        ));
    }

    if secrets.source == SecretSource::Railway {
        // Railway has no path-scoped API. Keep the historical one-service,
        // one-fetch contract and reject composition before any source access.
        if paths.len() != 1
            || !paths[0].required_keys.is_empty()
            || !paths[0].allow_overrides.is_empty()
        {
            return Err(invalid_backend_secret_path(
                "Railway supports only the legacy scalar backend secret path",
            ));
        }
        return Ok(());
    }

    let mut seen_paths = BTreeSet::new();
    for (index, descriptor) in paths.iter().enumerate() {
        validate_infisical_path(&descriptor.path)?;
        if !seen_paths.insert(descriptor.path.as_str()) {
            return Err(invalid_backend_secret_path(format!(
                "backend secret path `{}` is declared more than once",
                descriptor.path
            )));
        }
        validate_secret_key_list(&descriptor.required_keys, "required_keys")?;
        validate_secret_key_list(&descriptor.allow_overrides, "allow_overrides")?;
        if index == 0 && !descriptor.allow_overrides.is_empty() {
            return Err(invalid_backend_secret_path(
                "the first backend secret path cannot allow overrides",
            ));
        }
    }
    Ok(())
}

fn validate_infisical_path(path: &str) -> Result<()> {
    if path.is_empty() || path.trim() != path || !path.starts_with('/') || path == "/" {
        return Err(invalid_backend_secret_path(
            "Infisical backend secret paths must be non-empty absolute paths",
        ));
    }
    if path.bytes().any(|byte| byte.is_ascii_control())
        || path.contains(['?', '#', '@', ':', '\\'])
        || path.split('/').skip(1).any(|segment| {
            !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
    {
        return Err(invalid_backend_secret_path(
            "Infisical backend secret paths contain unsupported characters",
        ));
    }
    let parsed = Path::new(path);
    if path
        .split('/')
        .skip(1)
        .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
        || parsed.components().any(|component| {
            matches!(
                component,
                std::path::Component::CurDir
                    | std::path::Component::ParentDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(invalid_backend_secret_path(
            "Infisical backend secret paths cannot contain relative or escaping components",
        ));
    }
    Ok(())
}

fn validate_secret_key_list(keys: &[String], field: &str) -> Result<()> {
    let mut seen = BTreeSet::new();
    for key in keys {
        config::validate_env_name(key)?;
        if !seen.insert(key.as_str()) {
            return Err(invalid_backend_secret_path(format!(
                "backend secret {field} contains duplicate variable `{key}`"
            )));
        }
    }
    Ok(())
}

fn invalid_backend_secret_path(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Usage,
        "invalid_backend_secret_path",
        message.into(),
    )
    .with_suggestion(
        "Use strict absolute Infisical descriptors with unique environment-variable names.",
    )
}

/// Walk up from `start` returning the nearest [`WORKSPACE_FILE_NAME`], exactly
/// like [`crate::config::discover`] does for `.repobox.yml`.
pub fn discover(start: &Path) -> Option<PathBuf> {
    let mut current = start;
    loop {
        let candidate = current.join(WORKSPACE_FILE_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        current = current.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_environment_names_exclude_every_form_that_smuggles_a_value() {
        for accepted in [
            "DATABASE_URL",
            "_PRIVATE",
            "a1",
            "POSTGRES_HOST_AUTH_METHOD",
        ] {
            assert!(valid_environment_name(accepted), "{accepted}");
        }
        for rejected in ["", "1TOKEN", "API TOKEN", "API-TOKEN", "TÖKEN", "KEY=value"] {
            assert!(!valid_environment_name(rejected), "{rejected}");
        }
    }

    #[test]
    fn container_runtime_control_names_are_matched_by_prefix_and_exact_case() {
        for control in [
            "DOCKER_HOST",
            "DOCKER_CONTEXT",
            "DOCKER_CONFIG",
            "COMPOSE_FILE",
            "COMPOSE_PROJECT_NAME",
            "COMPOSE_A_VARIABLE_DOCKER_HAS_NOT_ADDED_YET",
        ] {
            assert!(is_container_runtime_control_name(control), "{control}");
        }
        // Docker reads these names in upper case only, and a name that merely
        // contains one is an ordinary container input.
        for ordinary in [
            "docker_host",
            "Docker_Host",
            "MY_DOCKER_HOST",
            "DOCKERIZED",
            "COMPOSER_HOME",
            "POSTGRES_HOST_AUTH_METHOD",
        ] {
            assert!(!is_container_runtime_control_name(ordinary), "{ordinary}");
        }
    }

    #[test]
    fn a_local_state_recipe_without_an_environment_block_parses_and_stays_empty() {
        let local: StateLocalConfig = serde_yaml_ng::from_str(
            "image: redis:8-alpine\nhost_port: 16379\ncontainer_port: 6379\ncommand: [redis-server]\n",
        )
        .expect("a recipe that predates the environment block must parse");
        assert!(local.environment.is_empty());
        assert!(
            !serde_yaml_ng::to_string(&local)
                .expect("serialize recipe")
                .contains("environment")
        );
    }

    #[test]
    fn stamp_runner_schema_is_closed_and_omitted_from_required() {
        let schema = WorkspaceConfig::json_schema();
        let required = schema["required"]
            .as_array()
            .expect("WorkspaceConfig.required");
        assert_eq!(
            required
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>(),
            [
                "version",
                "workspace",
                "members",
                "data",
                "bindings",
                "state",
                "secrets"
            ]
        );
        assert!(schema["properties"].get("stamp_runner").is_some());
        let def = &schema["$defs"]["StampRunnerConfig"];
        assert_eq!(def["additionalProperties"], false);
        assert_eq!(def["required"], serde_json::json!(["member", "package"]));
        assert!(def["properties"].get("member").is_some());
        assert!(def["properties"].get("package").is_some());
        assert!(def["properties"].get("driver").is_none());
        assert!(def["properties"].get("argv").is_none());
        assert!(def["properties"].get("interpreter").is_none());
    }

    #[test]
    fn image_block_requires_tag_or_digest() {
        let error = ImageBindingConfig {
            registry: "ghcr.io".to_owned(),
            repository: "platform/api".to_owned(),
            tag: None,
            digest: None,
        }
        .validate("api")
        .expect_err("incomplete image block");
        assert_eq!(error.code, "image_reference_incomplete");
        assert_eq!(error.kind, ErrorKind::Usage);
    }

    fn secrets_with_divergence(entries: &[(&str, &str)]) -> SecretsConfig {
        SecretsConfig {
            source: SecretSource::Infisical,
            paths: SecretPaths {
                backend: serde_yaml_ng::from_str("/shared").unwrap(),
                frontend: "/frontend".to_owned(),
                tooling: "/repobox".to_owned(),
            },
            generated_stable: Vec::new(),
            overrides: BTreeMap::new(),
            bundle_divergence: entries
                .iter()
                .map(|(name, member)| ((*name).to_owned(), (*member).to_owned()))
                .collect(),
        }
    }

    fn member(name: &str) -> MemberConfig {
        MemberConfig {
            name: name.to_owned(),
            repo: "abhirupghosh/example".to_owned(),
            path: std::path::PathBuf::from("."),
            git: GitConfig::default(),
        }
    }

    #[test]
    fn bundle_divergence_defaults_empty_so_existing_manifests_parse() {
        // No `bundle_divergence:` key at all — the field is additive, so every
        // manifest written before it existed must still deserialize.
        let secrets: SecretsConfig = serde_yaml_ng::from_str(
            "source: infisical\npaths:\n  backend: /shared\n  frontend: /frontend\n  tooling: /repobox\n",
        )
        .expect("a manifest without bundle_divergence still parses");
        assert!(secrets.bundle_divergence.is_empty());
        validate_bundle_divergence(&secrets, &[]).expect("an empty map needs no members");
    }

    #[test]
    fn bundle_divergence_must_name_a_declared_member() {
        let secrets = secrets_with_divergence(&[("WORKOS_API_KEY", "frontend")]);
        validate_bundle_divergence(&secrets, &[member("backend"), member("frontend")])
            .expect("a declared member resolves");

        let error = validate_bundle_divergence(&secrets, &[member("backend")])
            .expect_err("a member that does not exist must be rejected");
        assert_eq!(error.code, "unknown_member_reference");
        assert_eq!(error.kind, ErrorKind::Usage);
    }

    #[test]
    fn legacy_scalar_backend_normalizes_and_vector_is_canonical() {
        let paths: BackendSecretPaths = serde_yaml_ng::from_str("/api").unwrap();
        assert_eq!(
            paths.descriptors(),
            [BackendSecretPath {
                path: "/api".to_owned(),
                required_keys: Vec::new(),
                allow_overrides: Vec::new(),
            }]
        );
        let canonical = serde_yaml_ng::to_string(&paths).unwrap();
        assert!(canonical.contains("- path: /api"));
        assert!(canonical.contains("required_keys: []"));
        assert!(canonical.contains("allow_overrides: []"));

        let schema = WorkspaceConfig::json_schema();
        let backend = &schema["$defs"]["BackendSecretPaths"];
        let alternatives = backend["anyOf"]
            .as_array()
            .or_else(|| backend["oneOf"].as_array())
            .expect("backend schema exposes the compatibility alternatives");
        assert!(alternatives.iter().any(|shape| shape["type"] == "string"));
        assert!(alternatives.iter().any(|shape| shape["type"] == "array"));
    }

    #[test]
    fn xata_workspace_branch_contract_allows_preprod_source_and_refuses_base_target() {
        let raw =
            include_str!("../../repobox/tests/fixtures/neura-workspace/repobox.workspace.yml");
        let config = WorkspaceConfig::from_yaml(raw).unwrap();
        let branch = config.state["postgres"].branch.as_ref().unwrap();
        branch.validate_target("rbx-pr-149").unwrap();
        assert_eq!(
            branch.validate_target("preprod").unwrap_err().code,
            "workspace_branch_xata_invalid"
        );
        assert_eq!(
            branch.validate_target("main").unwrap_err().code,
            "workspace_branch_xata_invalid"
        );
        assert_eq!(
            branch.validate_target("prod").unwrap_err().code,
            "workspace_branch_xata_invalid"
        );

        for invalid in [
            raw.replace("provider: xata", "provider: planetscale"),
            raw.replace("organization: org000", "organization: ''"),
            raw.replace(
                "organization: org000",
                "organization: https://forbidden.example",
            ),
            raw.replace("runtime_role: pepper_app", "runtime_role: postgres"),
            raw.replace(
                "runtime_role: pepper_app",
                "runtime_role: pepper_app\n      token: forbidden",
            ),
            raw.replace(
                "runtime_role: pepper_app",
                "runtime_role: pepper_app\n      connection_string: postgresql://forbidden",
            ),
            raw.replace(
                "runtime_role: pepper_app",
                "runtime_role: pepper_app\n      unknown: forbidden",
            ),
        ] {
            assert!(WorkspaceConfig::from_yaml(&invalid).is_err());
        }
    }

    #[test]
    fn xata_workspace_branch_declares_the_read_replica_count_xata_reports() {
        let raw =
            include_str!("../../repobox/tests/fixtures/neura-workspace/repobox.workspace.yml");
        let config = WorkspaceConfig::from_yaml(raw).unwrap();
        let mut branch = config.state["postgres"].branch.clone().unwrap();

        // Xata reports `configuration.replicas: 0` for a standard branch and for
        // the preprod parent it inherits from, so 0 has to be declarable or no
        // manifest can ever match a created branch.
        branch.replicas = 0;
        branch
            .validate_xata()
            .expect("zero read replicas is what Xata reports");
        assert!(matches!(
            branch.xata_remote().unwrap(),
            RemoteServiceConfig::Xata { replicas: 0, .. }
        ));

        branch.replicas = 256;
        assert_eq!(
            branch
                .validate_xata()
                .expect_err("a count Xata cannot express stays refused")
                .code,
            "workspace_branch_xata_invalid"
        );
    }
}
