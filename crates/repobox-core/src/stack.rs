//! Wire types for the `repobox stack` command family.
//!
//! These types are the machine-readable contract every `repobox stack`
//! subcommand serializes as the `data` payload of a
//! [`crate::output::SuccessEnvelope`]. P1's resolver fills them; agents and
//! AX-6's golden files read them.
//!
//! Two serialization rules are deliberate and load-bearing:
//!
//! 1. **Optional fields serialize as explicit JSON `null`.** Unlike
//!    [`crate::RepoboxError`], which uses `skip_serializing_if =
//!    "Option::is_none"`, the stack rows here intentionally do NOT skip
//!    absent optionals. Every row exposes a stable key set so agents and
//!    golden files can rely on `member`, `url`, `health`, `namespace`, and
//!    `guard` always being present (as `null` when unset). To keep the
//!    generated JSON schema in agreement with that wire promise, these
//!    always-present-but-nullable fields carry
//!    `#[schemars(with = "RequiredNull<T>")]`: schemars would otherwise treat
//!    a bare `Option<T>` as an omittable (non-`required`) property, letting
//!    schema-valid payloads drop keys the runtime always emits. `RequiredNull`
//!    reproduces `Option<T>`'s nullable schema byte-for-byte while listing the
//!    field in the schema's `required` array.
//! 2. **`EnvAssignment` carries names, layer, and provenance ONLY — never
//!    values.** No stack JSON can leak a secret, because the value of an
//!    environment variable is never part of the wire type.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::marker::PhantomData;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

use crate::output::PlannedCall;

/// Schema-only marker used via `#[schemars(with = "RequiredNull<T>")]` on the
/// always-present-but-nullable fields.
///
/// Its JSON schema is byte-for-byte identical to `Option<T>`'s (so the wire
/// value may be the `T` shape or explicit `null`), but because it is not itself
/// an `Option`, schemars keeps the annotated field in the enclosing object's
/// `required` array. That is precisely the "stable key set, values may be
/// `null`" contract these types promise — a bare `Option<T>` would instead be
/// emitted as an optional (omittable) property, contradicting the runtime
/// serializer which always writes the key. This type is never constructed; it
/// exists only to carry a schema.
struct RequiredNull<T>(PhantomData<T>);

impl<T: JsonSchema> JsonSchema for RequiredNull<T> {
    fn inline_schema() -> bool {
        <Option<T> as JsonSchema>::inline_schema()
    }

    fn schema_name() -> Cow<'static, str> {
        <Option<T> as JsonSchema>::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        <Option<T> as JsonSchema>::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        <Option<T> as JsonSchema>::json_schema(generator)
    }

    // `_schemars_private_is_option()` deliberately falls back to the trait
    // default of `false`, which is what makes the field `required`.
}

/// The resolved mode of a single binding (§3.3).
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingMode {
    Shared,
    Local,
    Branch,
    Hosted,
    Image,
    Off,
}

/// Where a binding's resolved mode came from (§2 'Agents').
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeSource {
    Flag,
    Env,
    Guard,
    Manifest,
}

/// Whether a binding names a code service or a piece of state.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingKind {
    Code,
    State,
}

/// The three environment layers (§3.2): L1 base, L2 isolation, L3 attachment.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvLayer {
    Base,
    Isolation,
    Attachment,
}

/// Named guards that can force a binding's mode.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardCode {
    SharedTemporalRefused,
    MigrationAgainstSharedDataRefused,
    RedisNeverShared,
    NatsRequiredForOutbox,
    SharedFrontendIsShared,
    HostedModalForcesLocalCode,
}

impl GuardCode {
    /// The stable `snake_case` identifier for this guard.
    pub const fn as_str(self) -> &'static str {
        match self {
            GuardCode::SharedTemporalRefused => "shared_temporal_refused",
            GuardCode::MigrationAgainstSharedDataRefused => "migration_against_shared_data_refused",
            GuardCode::RedisNeverShared => "redis_never_shared",
            GuardCode::NatsRequiredForOutbox => "nats_required_for_outbox",
            GuardCode::SharedFrontendIsShared => "shared_frontend_is_shared",
            GuardCode::HostedModalForcesLocalCode => "hosted_modal_forces_local_code",
        }
    }
}

/// A guard that fired on a binding, forcing its mode and explaining why.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct GuardApplication {
    pub code: GuardCode,
    pub forced_mode: BindingMode,
    #[schemars(with = "RequiredNull<BindingMode>")]
    pub requested_mode: Option<BindingMode>,
    pub reason: String,
    #[schemars(with = "RequiredNull<String>")]
    pub override_command: Option<String>,
}

/// A single resolved binding in a stack plan or status.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct StackBinding {
    pub name: String,
    #[schemars(with = "RequiredNull<String>")]
    pub member: Option<String>,
    pub kind: BindingKind,
    pub mode: BindingMode,
    pub mode_source: ModeSource,
    #[schemars(with = "RequiredNull<String>")]
    pub url: Option<String>,
    #[schemars(with = "RequiredNull<String>")]
    pub health: Option<String>,
    #[schemars(with = "RequiredNull<String>")]
    pub namespace: Option<String>,
    #[schemars(with = "RequiredNull<GuardApplication>")]
    pub guard: Option<GuardApplication>,
    pub publishes: BTreeMap<String, String>,
    /// Digest-pinned image selected for `BindingMode::Image`.
    ///
    /// Additive optional field on the stable key set: explicit JSON `null`
    /// when the binding is not image-backed, `sha256:...` after image mode
    /// resolves.
    #[schemars(with = "RequiredNull<String>")]
    pub image_digest: Option<String>,
}

/// An environment variable assignment: names, layer, and provenance ONLY.
///
/// The variable's value is never part of this type, so no stack JSON can
/// leak a secret.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct EnvAssignment {
    pub name: String,
    pub layer: EnvLayer,
    pub source: String,
    pub build_arg: bool,
    pub secret: bool,
}

/// The isolation namespace and the env vars that project it (§3.2).
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct IsolationPlan {
    pub namespace: String,
    pub namespace_env: BTreeMap<String, String>,
}

/// A non-fatal warning surfaced while planning a stack.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct StackWarning {
    pub code: String,
    pub message: String,
    #[schemars(with = "RequiredNull<String>")]
    pub suggestion: Option<String>,
}

/// What a host-side readiness probe proved about a hosted runtime.
///
/// `not_checked` is the honest answer whenever no probe ran — a `--dry-run`
/// plan, or a `--detach` launch that deliberately skipped the gate. It never
/// means "ready". `ready` is only ever set by an observed HTTP `200` from the
/// host; `000` and `502` are `not_ready`, and `unknown` covers "no gateway URL
/// exists yet" or "the probe itself could not run".
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedReadiness {
    /// No readiness probe was performed. Never implies the stack is up.
    #[default]
    NotChecked,
    /// A host-side probe ran but could not classify the gateway.
    Unknown,
    /// A host-side probe ran and the gateway is not serving yet.
    NotReady,
    /// A host-side probe observed HTTP 200 on the gateway health path.
    Ready,
}

/// Whole-stack hosted runtime selected for a plan or status snapshot.
///
/// Ids and URLs are always present and JSON `null` until a launch record and
/// tunnels exist. Location is `sandbox` for Modal; it is not a `BindingMode`.
/// `readiness` is the host-side probe verdict and defaults to `not_checked`.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct HostedRuntimeInfo {
    pub driver: String,
    pub location: String,
    #[schemars(with = "RequiredNull<String>")]
    pub sandbox_id: Option<String>,
    #[schemars(with = "RequiredNull<String>")]
    pub sandbox_name: Option<String>,
    #[schemars(with = "RequiredNull<String>")]
    pub gateway_url: Option<String>,
    #[schemars(with = "RequiredNull<String>")]
    pub minio_url: Option<String>,
    pub readiness: HostedReadiness,
}

/// The full plan a `repobox stack` mutation would execute.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct StackPlan {
    pub operation: String,
    pub workspace: String,
    pub workspace_id: String,
    pub environment: String,
    pub bindings: Vec<StackBinding>,
    pub isolation: IsolationPlan,
    pub environment_variables: Vec<EnvAssignment>,
    pub warnings: Vec<StackWarning>,
    pub provider_calls: Vec<PlannedCall>,
    pub generated_artifacts: Vec<String>,
    #[schemars(with = "RequiredNull<HostedRuntimeInfo>")]
    pub runtime: Option<HostedRuntimeInfo>,
}

/// The observed health of a binding at status time.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingHealth {
    Unknown,
    Starting,
    Healthy,
    Unhealthy,
    NotApplicable,
}

/// A binding as observed by `repobox stack status`.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct StackStatusBinding {
    #[serde(flatten)]
    pub binding: StackBinding,
    pub health_state: BindingHealth,
    #[schemars(with = "RequiredNull<u32>")]
    pub pid: Option<u32>,
    #[schemars(with = "RequiredNull<String>")]
    pub detail: Option<String>,
}

/// The live status of a workspace's stack.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct StackStatus {
    pub workspace: String,
    pub environment: String,
    pub bindings: Vec<StackStatusBinding>,
    pub isolation: IsolationPlan,
    #[schemars(with = "RequiredNull<HostedRuntimeInfo>")]
    pub runtime: Option<HostedRuntimeInfo>,
}

/// Local running inventory for `repobox stack list` without `--remote`.
///
/// `running` is this workspace and environment's local supervised stack:
/// `LiveExact` native supervisors or workloads, or live Compose/image inspect. Incomplete
/// cleanup journals and recorded image digests are leftover metadata. A cold
/// workspace is success with `running: false`. Remote Xata listing stays on
/// `stack list --remote`.
///
/// A hosted launch record for this workspace and environment also counts as
/// running: `runtime` then carries the hosted provider, its sandbox identity,
/// and its gateway URL. `stack list` never probes the network, so hosted
/// `runtime.readiness` on this payload is always `not_checked` — use
/// `stack status` for a live readiness verdict.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct StackList {
    pub workspace: String,
    pub environment: String,
    pub running: bool,
    #[schemars(with = "RequiredNull<HostedRuntimeInfo>")]
    pub runtime: Option<HostedRuntimeInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_string<T: Serialize>(value: &T) -> String {
        serde_json::to_value(value)
            .unwrap()
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn stack_list_serializes_the_local_inventory_shape() {
        let list = StackList {
            workspace: "demo".to_string(),
            environment: "sandbox-demo".to_string(),
            running: false,
            runtime: None,
        };
        assert_eq!(
            serde_json::to_value(&list).unwrap(),
            serde_json::json!({
                "workspace": "demo",
                "environment": "sandbox-demo",
                "running": false,
                "runtime": null
            })
        );
    }

    #[test]
    fn binding_modes_serialize_to_snake_case() {
        assert_eq!(to_string(&BindingMode::Shared), "shared");
        assert_eq!(to_string(&BindingMode::Local), "local");
        assert_eq!(to_string(&BindingMode::Branch), "branch");
        assert_eq!(to_string(&BindingMode::Hosted), "hosted");
        assert_eq!(to_string(&BindingMode::Image), "image");
        assert_eq!(to_string(&BindingMode::Off), "off");
    }

    #[test]
    fn mode_sources_serialize_to_snake_case() {
        assert_eq!(to_string(&ModeSource::Flag), "flag");
        assert_eq!(to_string(&ModeSource::Env), "env");
        assert_eq!(to_string(&ModeSource::Guard), "guard");
        assert_eq!(to_string(&ModeSource::Manifest), "manifest");
    }

    #[test]
    fn guard_codes_serialize_to_snake_case() {
        let cases = [
            (GuardCode::SharedTemporalRefused, "shared_temporal_refused"),
            (
                GuardCode::MigrationAgainstSharedDataRefused,
                "migration_against_shared_data_refused",
            ),
            (GuardCode::RedisNeverShared, "redis_never_shared"),
            (GuardCode::NatsRequiredForOutbox, "nats_required_for_outbox"),
            (
                GuardCode::SharedFrontendIsShared,
                "shared_frontend_is_shared",
            ),
            (
                GuardCode::HostedModalForcesLocalCode,
                "hosted_modal_forces_local_code",
            ),
        ];
        for (code, expected) in cases {
            assert_eq!(to_string(&code), expected);
            assert_eq!(code.as_str(), expected);
        }
    }

    #[test]
    fn guard_code_as_str_values_are_unique() {
        let values = [
            GuardCode::SharedTemporalRefused.as_str(),
            GuardCode::MigrationAgainstSharedDataRefused.as_str(),
            GuardCode::RedisNeverShared.as_str(),
            GuardCode::NatsRequiredForOutbox.as_str(),
            GuardCode::SharedFrontendIsShared.as_str(),
            GuardCode::HostedModalForcesLocalCode.as_str(),
        ];
        let unique: std::collections::BTreeSet<_> = values.iter().collect();
        assert_eq!(unique.len(), values.len());
    }

    fn sample_plan() -> StackPlan {
        StackPlan {
            operation: "up".to_string(),
            workspace: "acme".to_string(),
            workspace_id: "ws_123".to_string(),
            environment: "preprod".to_string(),
            bindings: vec![StackBinding {
                name: "api".to_string(),
                member: Some("backend".to_string()),
                kind: BindingKind::Code,
                mode: BindingMode::Branch,
                mode_source: ModeSource::Flag,
                url: Some("https://api.example".to_string()),
                health: Some("healthy".to_string()),
                namespace: Some("acme-branch".to_string()),
                guard: Some(GuardApplication {
                    code: GuardCode::RedisNeverShared,
                    forced_mode: BindingMode::Local,
                    requested_mode: Some(BindingMode::Shared),
                    reason: "redis is never shared".to_string(),
                    override_command: Some("repobox stack up --redis local".to_string()),
                }),
                publishes: BTreeMap::from([("API_URL".to_string(), "url".to_string())]),
                image_digest: None,
            }],
            isolation: IsolationPlan {
                namespace: "acme-branch".to_string(),
                namespace_env: BTreeMap::from([(
                    "REPOBOX_NAMESPACE".to_string(),
                    "acme-branch".to_string(),
                )]),
            },
            environment_variables: vec![EnvAssignment {
                name: "DATABASE_URL".to_string(),
                layer: EnvLayer::Attachment,
                source: "manifest".to_string(),
                build_arg: false,
                secret: true,
            }],
            warnings: vec![StackWarning {
                code: "slow".to_string(),
                message: "warming up".to_string(),
                suggestion: None,
            }],
            provider_calls: vec![PlannedCall {
                provider: "planetscale".to_string(),
                action: "branch".to_string(),
                resource: "acme/main".to_string(),
            }],
            generated_artifacts: vec![".repobox/stack.env".to_string()],
            runtime: None,
        }
    }

    #[test]
    fn stack_plan_round_trips_unchanged() {
        let plan = sample_plan();
        let json = serde_json::to_value(&plan).unwrap();
        let back: StackPlan = serde_json::from_value(json.clone()).unwrap();
        let again = serde_json::to_value(&back).unwrap();
        assert_eq!(json, again);
    }

    #[test]
    fn binding_with_all_optionals_none_serializes_explicit_null() {
        let binding = StackBinding {
            name: "worker".to_string(),
            member: None,
            kind: BindingKind::State,
            mode: BindingMode::Off,
            mode_source: ModeSource::Manifest,
            url: None,
            health: None,
            namespace: None,
            guard: None,
            publishes: BTreeMap::new(),
            image_digest: None,
        };
        let json = serde_json::to_value(&binding).unwrap();
        let object = json.as_object().unwrap();
        for key in [
            "member",
            "url",
            "health",
            "namespace",
            "guard",
            "image_digest",
        ] {
            assert!(object.contains_key(key), "{key} must be present");
            assert!(object[key].is_null(), "{key} must serialize as null");
        }
    }

    /// The always-present-but-nullable fields must be listed in the schema's
    /// `required` array (matching the runtime's stable key set) while still
    /// accepting `null`, so schema-valid payloads cannot drop keys the
    /// serializer always emits.
    #[test]
    fn nullable_binding_keys_are_required_and_nullable_in_schema() {
        let schema = schemars::schema_for!(StackBinding);
        let value = serde_json::to_value(&schema).unwrap();

        let required: Vec<&str> = value["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for key in [
            "name",
            "member",
            "kind",
            "mode",
            "mode_source",
            "url",
            "health",
            "namespace",
            "guard",
            "publishes",
            "image_digest",
        ] {
            assert!(required.contains(&key), "{key} must be in `required`");
        }

        // The nullable scalars keep a `["string","null"]` type; `guard` keeps
        // its `anyOf` with a `null` branch — i.e. required does not strip null.
        for key in ["member", "url", "health", "namespace", "image_digest"] {
            let ty = &value["properties"][key]["type"];
            assert!(
                ty.as_array().unwrap().iter().any(|v| v == "null"),
                "{key} must still accept null"
            );
        }
        let guard_any_of = value["properties"]["guard"]["anyOf"].as_array().unwrap();
        assert!(
            guard_any_of.iter().any(|s| s["type"] == "null"),
            "guard must still accept null"
        );
    }

    /// `StackStatusBinding` flattens `StackBinding` and adds `pid`/`detail`;
    /// all nullable keys — flattened and direct — must be required.
    #[test]
    fn status_binding_nullable_keys_are_required_in_schema() {
        let schema = schemars::schema_for!(StackStatusBinding);
        let value = serde_json::to_value(&schema).unwrap();
        let required: Vec<&str> = value["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for key in [
            "member",
            "url",
            "health",
            "namespace",
            "guard",
            "image_digest",
            "health_state",
            "pid",
            "detail",
        ] {
            assert!(required.contains(&key), "{key} must be in `required`");
        }
    }

    #[test]
    fn hosted_runtime_ids_are_required_and_nullable_in_schema() {
        let schema = schemars::schema_for!(HostedRuntimeInfo);
        let value = serde_json::to_value(&schema).unwrap();
        let required: Vec<&str> = value["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for key in [
            "driver",
            "location",
            "sandbox_id",
            "sandbox_name",
            "gateway_url",
            "minio_url",
        ] {
            assert!(required.contains(&key), "{key} must be in `required`");
        }
        for key in ["sandbox_id", "sandbox_name", "gateway_url", "minio_url"] {
            let ty = &value["properties"][key]["type"];
            assert!(
                ty.as_array().unwrap().iter().any(|v| v == "null"),
                "{key} must still accept null"
            );
        }

        let info = HostedRuntimeInfo {
            driver: "modal".to_owned(),
            location: "sandbox".to_owned(),
            sandbox_id: None,
            sandbox_name: None,
            gateway_url: None,
            minio_url: None,
            readiness: HostedReadiness::NotChecked,
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["driver"], "modal");
        assert_eq!(json["location"], "sandbox");
        for key in ["sandbox_id", "sandbox_name", "gateway_url", "minio_url"] {
            assert!(json[key].is_null(), "{key} must serialize as null");
        }
        // An unprobed runtime block must never read as ready.
        assert_eq!(json["readiness"], "not_checked");
        assert_eq!(
            serde_json::to_value(HostedReadiness::Ready).unwrap(),
            "ready"
        );
        assert_eq!(
            serde_json::to_value(HostedReadiness::NotReady).unwrap(),
            "not_ready"
        );
        assert_eq!(
            serde_json::to_value(HostedReadiness::Unknown).unwrap(),
            "unknown"
        );
        let readiness_schema =
            serde_json::to_value(schemars::schema_for!(HostedRuntimeInfo)).unwrap();
        assert!(
            readiness_schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "readiness"),
            "readiness must always be present on the runtime block"
        );

        for schema in [
            serde_json::to_value(schemars::schema_for!(StackPlan)).unwrap(),
            serde_json::to_value(schemars::schema_for!(StackStatus)).unwrap(),
        ] {
            let required: Vec<&str> = schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert!(
                required.contains(&"runtime"),
                "runtime must be in `required`"
            );
            let any_of = schema["properties"]["runtime"]["anyOf"].as_array().unwrap();
            assert!(
                any_of.iter().any(|s| s["type"] == "null"),
                "runtime must still accept null"
            );
        }
    }
}
