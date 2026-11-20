use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::future::Future;
use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use repobox_core::identity::{namespace_prefix, provider_branch_name, validate_environment_name};
use repobox_core::jobs::{JobKind, JobRecord, JobStatus, JobStore, StepStatus};
use repobox_core::output::PlannedCall;
use repobox_core::paths::RepoboxPaths;
use repobox_core::provider::{DatabaseProvider, ObservedBranch};
use repobox_core::redaction::SecretRedactor;
use repobox_core::runtime::RuntimeDriver;
use repobox_core::runtime_selector::RuntimeSelector;
use repobox_core::stack::{
    BindingHealth, BindingKind, BindingMode, EnvAssignment, EnvLayer, GuardApplication, GuardCode,
    HostedReadiness, HostedRuntimeInfo, IsolationPlan, ModeSource, StackBinding, StackList,
    StackPlan, StackStatus, StackStatusBinding, StackWarning,
};
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::workspace::{
    self, BindingRole, EnvValueConfig, SecretSource, StateEnvBinding, StateLocalConfig,
    TierOverride, WorkspaceConfig, is_container_runtime_control_name, valid_environment_name,
};
use repobox_core::{ErrorKind, RepoboxError, Result};
use repobox_process::{RuntimeCleanupIdentity, RuntimeCleanupReport, RuntimeLogOptions};
use repobox_runtime_compose::{
    ComposeRuntime, GeneratedComposeSpec, GeneratedHealthcheck, GeneratedService,
    ImageBindingService, generate_project,
};
use repobox_runtime_daytona::{DaytonaRuntime, DesktopAction, DesktopPortSource, RestartTarget};
use repobox_runtime_hosted::lock::CheckoutLock as HostedCheckoutLock;
use repobox_runtime_hosted::roots::{HOSTED_FRONTEND_ROOT_ENV, HostedRootRequest, HostedRoots};
use repobox_runtime_hosted::runtime::{HostedRuntime, HostedRuntimeRegistry, UnreapedSandbox};
use repobox_runtime_hosted::selection::resolve_runtime;
use repobox_runtime_modal::{
    GATEWAY_HEALTH_PATH, HOSTED_START_SCRIPT, HostedBootContract, HostedCheckoutLockRelease,
    HostedRecord, Liveness, ModalRuntime, REQUIRED_RESTART_CONTRACT, ReadinessProbe, ReadyBudget,
    ReadyLeg, SUPERVISOR_CONTROL_NAMES, SUPERVISOR_DATA_MODE_SEED, SUPERVISOR_DB_POSTGRES,
    SUPERVISOR_DB_XATA, SeedRole, SupervisorContract, boot_control_env, compose_sandbox_env,
    ensure_start_contract, hosted_log_path, hosted_log_unavailable, is_supervisor_control,
    is_supervisor_generated, list_hosted_sandboxes, mark_hosted_record_ready, observe_readiness,
    plan_hosted_reap, reap_hosted_records, resolve_hosted_log_source, seed_role_for_checkout,
    start_contract_revision, supervisor_control_env, sweep_orphaned_hosted_secret_files,
    wait_until_ready,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::cli::{Cli, EnvironmentSelector, HostedDataMode, StackCommand, StackUpArgs};
use crate::credentials::{CredentialStore, derive_stable_secret};
use crate::environment::OperationCancellation;
use crate::output::Output;
use crate::remote_credentials::{MODAL, SkippedProvider, XATA};
use crate::secrets::{
    HostedSecretBundle, INFISICAL_WRAPPER_PASSPHRASE, InfisicalSource, RailwaySource,
    SharedAppRoleInfisicalSource, materialize_bundle_cancellable,
    materialize_hosted_infisical_bundles, materialize_ordered_infisical,
};
use crate::stamp::{StampIdentity, StampRunner};
use crate::supervisor::{
    RuntimeGroupKind, RuntimeSupervisor, SupervisedCleanupAttempt, SupervisedInstance,
};

/// How long `docker compose up --wait` may block before Repobox gives up on a
/// generated local-state project. Compose's own default is unbounded, which
/// would turn a healthcheck that never passes into a hung `stack up`.
const LOCAL_STATE_START_WAIT_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a started local state has to answer on its published host port.
/// Compose has already confirmed the container is running, so this only has to
/// cover first-boot initialization such as `initdb` on a cold volume.
const LOCAL_STATE_READY_TIMEOUT: Duration = Duration::from_mins(1);
/// How long a probe waits for the peer to speak or hang up before concluding it
/// is holding the connection open, and how long it waits between attempts.
const LOCAL_STATE_READY_HOLD: Duration = Duration::from_millis(250);
const LOCAL_STATE_READY_INTERVAL: Duration = Duration::from_millis(50);

pub(crate) const SERVICE_CONFIG_SOURCE_FILE: &str = "neura.config.deploy.yaml";
pub(crate) const SERVICE_CONFIG_OUTPUT_FILE: &str = "neura.config.yaml";
pub(crate) const SERVICE_CONFIG_ENV: &str = "NEURA_CONFIG_PATH";

/// A discovered, parsed workspace and the local paths used for its durable state.
#[derive(Clone, Debug)]
// The resolver packages consume all four fields; only `manifest_path` has no
// reader at dispatch time.
#[allow(dead_code)]
pub struct WorkspaceContext {
    pub workspace_root: PathBuf,
    pub manifest_path: PathBuf,
    pub config: WorkspaceConfig,
    pub paths: RepoboxPaths,
}

/// A committed attachment descriptor retained for P1B-3 expansion.
///
/// These values come directly from the workspace manifest. They never contain
/// a value fetched from a secret store or a generated/derived secret value.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) enum AttachmentConfig {
    Code(EnvValueConfig),
    State(StateEnvBinding),
}

/// Internal resolver state pairing the public wire row with manifest-only
/// descriptors needed by later guard and expansion packages.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct ResolvedBinding {
    wire: StackBinding,
    role: Option<BindingRole>,
    consumes: Vec<String>,
    local_exec_complete: bool,
    state_local: Option<StateLocalConfig>,
    publish_templates: BTreeMap<String, String>,
    attachment_env: BTreeMap<String, AttachmentConfig>,
    build_arg_names: BTreeSet<String>,
    off_tier_override: Option<TierOverride>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GuardSeverity {
    Force,
    Warn,
}

/// A private guard result retained for later status and execution packages.
///
/// `GuardCode` is the AX-3-owned wire identifier. Keeping it here instead of a
/// second string enum makes the internal resolver and public stack JSON agree
/// by construction.
#[derive(Clone, Debug, Eq, PartialEq)]
struct GuardOutcome {
    guard: GuardCode,
    forced_mode: Option<BindingMode>,
    reason: String,
    severity: GuardSeverity,
}

/// The private binding resolver result. Public JSON is produced from AX-3
/// wire types by later packages; this structure is never serialized itself.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct BindingTable {
    workspace: String,
    environment: String,
    bindings: Vec<ResolvedBinding>,
    isolation: IsolationPlan,
    reachability: StateReachability,
    guard_outcomes: Vec<GuardOutcome>,
    overridden_guards: Vec<GuardOutcome>,
    hosted_runtime: Option<RuntimeSelector>,
    /// The observed hosted runtime, once a launch record exists.
    ///
    /// Populated from `HostedLaunch`/`HostedRecord` after a real launch and by
    /// the hosted read surfaces; `None` means "selector only, nothing created"
    /// and plan/status then fall back to the all-null dry-run block.
    hosted_runtime_observed: Option<HostedRuntimeInfo>,
}

impl BindingTable {
    /// The `runtime` block plan and status serialize: the observed launch when
    /// one exists, otherwise the selector's all-null dry-run block.
    fn resolved_hosted_runtime(&self) -> Option<HostedRuntimeInfo> {
        self.hosted_runtime_observed
            .clone()
            .or_else(|| self.hosted_runtime.map(hosted_runtime_info))
    }
}

/// Process-private closure of bindings needed by locally executed code.
///
/// This deliberately does not extend the AX-3 wire contract. Non-local modes
/// are terminal nodes: they may be referenced, but their own dependencies do
/// not become local workloads.
#[derive(Clone, Debug, Default)]
struct StateReachability {
    nodes: BTreeSet<String>,
    local_states: BTreeSet<String>,
}

impl StateReachability {
    fn contains(&self, name: &str) -> bool {
        self.nodes.contains(name)
    }

    #[cfg(test)]
    fn contains_local_state(&self, name: &str) -> bool {
        self.local_states.contains(name)
    }
}

/// Secret-free liveness data supplied by the stack supervisor.
///
/// P1B-9 will populate these observations from durable process state. Until
/// then, status uses [`BindingObservation::default`] for every binding.
#[derive(Clone, Debug)]
pub(crate) struct BindingObservation {
    pub(crate) health: BindingHealth,
    pub(crate) pid: Option<u32>,
    pub(crate) detail: Option<String>,
}

impl Default for BindingObservation {
    fn default() -> Self {
        Self {
            health: BindingHealth::Unknown,
            pid: None,
            detail: None,
        }
    }
}

// P3-5A extends the version-2 journal additively. Keeping the version stable
// preserves recovery of journals written by the immediately preceding stack
// lifecycle package while the optional native_control block is validated
// independently.
const STACK_STATE_VERSION: u32 = 2;
const STACK_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
// Native supervisors apply STACK_SHUTDOWN_GRACE to their separate workload
// group before bounded exact-group reaping and endpoint removal. An outer
// failed-launch cleanup must not kill that supervisor halfway through its
// strictly longer internal cleanup transaction.
const NATIVE_SUPERVISOR_SHUTDOWN_GRACE: Duration = Duration::from_secs(20);
const STACK_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const STACK_LOCK_BACKOFF: Duration = Duration::from_millis(25);
const WORKSPACE_BRANCH_DATABASE_URL: &str = "REPOBOX_INTERNAL_WORKSPACE_BRANCH_DATABASE_URL";

pub(crate) struct WorkspaceBranchDependencies<'a> {
    pub provider: &'a dyn DatabaseProvider,
    pub stamp_runner: &'a dyn StampRunner,
    pub parent_id: String,
}

pub(crate) fn command_requests_workspace_branch(
    manifest: &WorkspaceConfig,
    command: &StackCommand,
) -> bool {
    let default_branch = manifest
        .state
        .get("postgres")
        .is_some_and(|state| state.default_mode == repobox_core::workspace::BindingMode::Branch);
    let env_branch = env::var_os("REPOBOX_BRANCH").is_some_and(|value| {
        value
            .to_string_lossy()
            .split(',')
            .any(|name| name == "postgres")
    });
    let env_other = ["REPOBOX_LOCAL", "REPOBOX_SHARED", "REPOBOX_OFF"]
        .iter()
        .any(|name| {
            env::var_os(name).is_some_and(|value| {
                value
                    .to_string_lossy()
                    .split(',')
                    .any(|entry| entry == "postgres")
            })
        });
    match command {
        StackCommand::Up(args) => {
            if args.branch.iter().any(|name| name == "postgres") {
                return true;
            }
            if args
                .local
                .iter()
                .chain(&args.shared)
                .chain(&args.off)
                .any(|name| name == "postgres")
            {
                return false;
            }
            env_branch || (!env_other && default_branch)
        }
        StackCommand::Exec(_) => env_branch || (!env_other && default_branch),
        _ => false,
    }
}

pub(crate) async fn materialize_workspace_xata_api_key(
    manifest: &WorkspaceConfig,
    cancellation: &OperationCancellation,
) -> Result<String> {
    if !matches!(manifest.secrets.source, SecretSource::Infisical) {
        return Err(StackErrorCode::SecretBundleFailed
            .error("workspace Xata branch credentials require the Infisical tooling bundle"));
    }
    let bundle = materialize_bundle_cancellable(
        &InfisicalSource,
        "preprod",
        crate::secrets::TOOLING_BUNDLE_PATH,
        cancellation,
    )
    .await?
    .0;
    bundle
        .get("XATA_ORG_API_KEY")
        .filter(|value| !value.is_empty())
        .cloned()
        .ok_or_else(|| {
            StackErrorCode::SecretBundleFailed.error(
            "the approved workspace branch operation requires XATA_ORG_API_KEY in preprod:/repobox",
        )
        })
}

fn crash_stack_coordinator_at(stage: &str) {
    if cfg!(debug_assertions) && env::var("REPOBOX_TEST_STACK_CRASH_STAGE").as_deref() == Ok(stage)
    {
        std::process::exit(86);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PersistedProcessPhase {
    Pending,
    SupervisorRegistered,
    Running,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PersistedNativePhase {
    Running,
    RestartIntent,
    RestartGated,
    Exited,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistedNativeControl {
    endpoint_name: String,
    socket_device: u64,
    socket_inode: u64,
    phase: PersistedNativePhase,
    restart_generation: u64,
    group_guard_pid: u32,
    group_guard_start_identity: String,
    old_pid: Option<u32>,
    old_start_identity: Option<String>,
    replacement_pid: Option<u32>,
    replacement_start_identity: Option<String>,
    replacement_group_guard_pid: Option<u32>,
    replacement_group_guard_start_identity: Option<String>,
    gate_released: bool,
    exit_classification: Option<String>,
    terminal_at_unix_ms: Option<u64>,
    retention: repobox_process::NativeRetentionCounters,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistedProcessState {
    binding: String,
    launch_token_sha256: String,
    phase: PersistedProcessPhase,
    supervisor_pid: Option<u32>,
    process_group_id: Option<i32>,
    supervisor_start_identity: Option<String>,
    workload_pid: Option<u32>,
    workload_start_identity: Option<String>,
    started_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_control: Option<PersistedNativeControl>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistedStackState {
    state_version: u32,
    invocation_id: String,
    launch_complete: bool,
    status: StackStatus,
    processes: Vec<PersistedProcessState>,
    #[serde(default)]
    runtimes: Vec<PersistedRuntimeState>,
    recorded_at_unix_ms: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistedRuntimeState {
    name: String,
    member: String,
    driver: String,
    cleanup_identity: RuntimeCleanupIdentity,
    #[serde(default)]
    cleanup_report: RuntimeCleanupReport,
    #[serde(default)]
    cleanup_complete: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct StackInvocationIdentity {
    invocation_id: String,
}

impl PersistedStackState {
    fn invocation_identity(&self) -> StackInvocationIdentity {
        StackInvocationIdentity {
            invocation_id: self.invocation_id.clone(),
        }
    }
}

/// Persistent same-inode advisory lock for every lifecycle journal operation.
struct StackStateReservation {
    _path: PathBuf,
    lock: Option<nix::fcntl::Flock<fs::File>>,
}

impl StackStateReservation {
    fn acquire(state_path: &Path) -> Result<Self> {
        Self::acquire_named(state_path, "state.lock", "stack lock", STACK_LOCK_TIMEOUT)
    }

    fn acquire_named(
        state_path: &Path,
        file_name: &str,
        description: &str,
        timeout: Duration,
    ) -> Result<Self> {
        let parent = state_path.parent().ok_or_else(|| {
            invalid_stack_state(format!(
                "stack state path {} has no parent",
                state_path.display()
            ))
        })?;
        fs::create_dir_all(parent).map_err(|error| {
            invalid_stack_state(format!(
                "could not create stack state directory {}: {error}",
                parent.display()
            ))
        })?;
        let path = parent.join(file_name);
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(|error| {
            invalid_stack_state(format!(
                "could not open {description} {}: {error}",
                path.display()
            ))
        })?;
        let deadline = std::time::Instant::now() + timeout;
        let lock = loop {
            match nix::fcntl::Flock::lock(
                file.try_clone()
                    .map_err(|error| invalid_stack_state(error.to_string()))?,
                nix::fcntl::FlockArg::LockExclusiveNonblock,
            ) {
                Ok(lock) => break lock,
                Err((_, nix::errno::Errno::EWOULDBLOCK))
                    if std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(STACK_LOCK_BACKOFF);
                }
                Err((_, nix::errno::Errno::EWOULDBLOCK)) => {
                    return Err(invalid_stack_state(format!(
                        "timed out acquiring {description} {}",
                        path.display()
                    )));
                }
                Err((_, error)) => {
                    return Err(invalid_stack_state(format!(
                        "could not acquire {description} {}: {error}",
                        path.display()
                    )));
                }
            }
        };
        Ok(Self {
            _path: path,
            lock: Some(lock),
        })
    }

    fn release(&mut self) {
        self.lock.take();
    }

    #[cfg(test)]
    fn acquire_without_waiting(state_path: &Path) -> Result<Self> {
        Self::acquire_named(state_path, "state.lock", "stack lock", Duration::ZERO)
    }
}

/// Coordinator-only ownership lock for the intent-only launch window.
///
/// Supervisors never acquire or inherit ownership of this lock. A competing
/// `stack up` therefore cannot reclaim a pending journal while its coordinator
/// is alive, while process exit or a host crash releases the advisory lock and
/// keeps intent-only recovery possible without persisting another PID.
struct StackLaunchReservation {
    _reservation: StackStateReservation,
}

impl StackLaunchReservation {
    fn acquire(state_path: &Path) -> Result<Self> {
        StackStateReservation::acquire_named(
            state_path,
            "state.launch.lock",
            "stack launch lock",
            STACK_LOCK_TIMEOUT,
        )
        .map(|reservation| Self {
            _reservation: reservation,
        })
    }

    #[cfg(test)]
    fn acquire_without_waiting(state_path: &Path) -> Result<Self> {
        StackStateReservation::acquire_named(
            state_path,
            "state.launch.lock",
            "stack launch lock",
            Duration::ZERO,
        )
        .map(|reservation| Self {
            _reservation: reservation,
        })
    }
}

fn with_stack_lock<T>(state_path: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    let _reservation = StackStateReservation::acquire(state_path)?;
    action()
}

/// Secret-free values contributed by the resolved workspace bindings.
///
/// Generated secrets remain as committed descriptors until P1B-7 resolves
/// them through the dedicated stable-secret implementation. This internal
/// type is deliberately not serializable: status and dry-run output use the
/// public AX-3 wire types instead.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct AttachmentPlan {
    values: BTreeMap<String, String>,
    templates: BTreeMap<String, String>,
    build_arg_names: BTreeSet<String>,
    generated: BTreeMap<String, repobox_core::workspace::GeneratedSecretConfig>,
}

/// Fully resolved, process-private environment for stack exec recipes.
///
/// Values never cross the output boundary. Public plans are built from
/// `layers` and `build_args`, which carry names and provenance only.
#[derive(Clone)]
pub(crate) struct StackEnvironment {
    pub(crate) variables: BTreeMap<String, String>,
    pub(crate) build_args: BTreeMap<String, String>,
    pub(crate) redactor: SecretRedactor,
    pub(crate) layers: BTreeMap<String, &'static str>,
    /// Member name -> the names and values that member takes instead of the
    /// shared `variables` entry.  Applied at launch, so a divergent secret
    /// reaches only the member entitled to it.
    pub(crate) member_overrides: BTreeMap<String, BTreeMap<String, String>>,
    /// Non-secret source descriptors for ordered backend values.  Other base
    /// values deliberately retain the existing generic `base` provenance.
    pub(crate) base_sources: BTreeMap<String, String>,
}

/// Secret name -> (member receiving the frontend copy, that copy).
type DivergentBundle = BTreeMap<String, (String, String)>;

/// The exact environment one member's workloads receive.
///
/// The shared bundle carries the backend copy of a divergent secret, so a
/// member entitled to a different copy only gets it by resolving through here.
/// Every launch path must: a path that reads `StackEnvironment::variables`
/// directly hands that member the wrong credential, silently and without an
/// error. Taking the whole `StackEnvironment` rather than a bare map is
/// deliberate — it makes that mistake harder for a future path to make.
fn environment_for_member(
    environment: &StackEnvironment,
    member: Option<&str>,
) -> BTreeMap<String, String> {
    let mut variables = environment.variables.clone();
    let Some(overrides) = member.and_then(|member| environment.member_overrides.get(member)) else {
        return variables;
    };
    for (name, value) in overrides {
        variables.insert(name.clone(), value.clone());
    }
    variables
}

#[derive(Clone, Copy)]
struct BaseBundleRef<'a> {
    variables: &'a BTreeMap<String, String>,
    sources: Option<&'a BTreeMap<String, String>>,
    /// Copies the frontend bundle holds and the backend bundle does not, which
    /// `variables` deliberately does not carry: they belong to one member each
    /// rather than to the shared environment.
    divergent: Option<&'a DivergentBundle>,
}

/// Ordered, secret-free source metadata emitted beside a dry-run plan.
///
/// This stays private so P1B-11 can expose every descriptor, including paths
/// with no declared keys, without changing AX-3's public `StackPlan` or
/// `EnvAssignment` wire types. The surrounding stream envelope supplies the
/// additive `schema_version: 1` contract.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct PlannedSecretSource {
    source: String,
    required_keys: Vec<String>,
    allow_overrides: Vec<String>,
}

impl<'a> BaseBundleRef<'a> {
    #[cfg(test)]
    fn plain(variables: &'a BTreeMap<String, String>) -> Self {
        Self {
            variables,
            sources: None,
            divergent: None,
        }
    }

    #[cfg(test)]
    fn with_divergence(
        variables: &'a BTreeMap<String, String>,
        divergent: &'a DivergentBundle,
    ) -> Self {
        Self {
            variables,
            sources: None,
            divergent: Some(divergent),
        }
    }

    fn with_sources(
        variables: &'a BTreeMap<String, String>,
        sources: &'a BTreeMap<String, String>,
        divergent: &'a DivergentBundle,
    ) -> Self {
        Self {
            variables,
            sources: Some(sources),
            divergent: Some(divergent),
        }
    }
}

impl std::fmt::Debug for StackEnvironment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StackEnvironment")
            .field("variable_names", &self.variables.keys().collect::<Vec<_>>())
            .field(
                "build_arg_names",
                &self.build_args.keys().collect::<Vec<_>>(),
            )
            .field("layers", &self.layers)
            .finish_non_exhaustive()
    }
}

const LAYER_BASE: &str = "base";
const LAYER_ISOLATION: &str = "isolation";
const LAYER_ATTACHMENT: &str = "attachment";
const TOOLING_READ_ONLY_DATABASE_URL: &str = "XATA_PREPROD_RO_URL";
const TOOLING_APP_ROLE_DATABASE_URL: &str = "XATA_PREPROD_APP_URL";
const TOOLING_APP_ROLE_DESCRIPTOR: &str = "preprod:/repobox:XATA_PREPROD_APP_URL";
const WORKSPACE_MASTER_KEY: &str = "REPOBOX_WORKSPACE_MASTER_KEY";

/// Secret-free description of the generated service configuration.
///
/// Only rewrite paths are retained for dry-run/status output. Their values
/// remain internal manifest descriptors and are never exposed by this plan.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) struct GeneratedServiceConfigPlan {
    target_path: PathBuf,
    rewrite_names: Vec<String>,
}

/// Inputs at the two user-controlled precedence levels. Keeping these maps
/// separate is what preserves `ModeSource::Flag` versus `ModeSource::Env`.
#[derive(Clone, Debug, Default)]
struct ModeSelections {
    flags: BTreeMap<String, BindingMode>,
    env: BTreeMap<String, BindingMode>,
}

/// The absolute directory a manifest member's `path` names.
///
/// An absolute `path` is taken as written; anything else is relative to the
/// workspace root, and a leading `..` is ordinary rather than suspect — the
/// Neura manifest puts its `frontend` member at `../neura-frontend`, a
/// sibling of the checkout. So this deliberately does **not** confine the
/// result to the workspace root the way `preflight.rs` and `stamp.rs` do:
/// those guard a directory repobox is about to run a command in, while this
/// only reports where a checkout is expected to be.
///
/// Existence is never decided here — the caller asks the filesystem, which
/// resolves symlinks and `..` correctly whatever this returned. What this does
/// is make the path *readable*, because it is the one an operator will be told
/// to `git clone` into, and `/home/me/platform/../neura-frontend` is a poor
/// thing to hand someone.
///
/// A `..` is therefore folded away only while that is provably the same path
/// the OS would reach: the root is canonicalized first, so it holds no
/// symlinks, and folding stops the moment a named component is appended. After
/// that the prefix may be a symlink, and `..` means "the parent of the link's
/// *target*" rather than "the parent of what is written" — so the rest is kept
/// verbatim and left for the filesystem to resolve.
fn member_checkout_path(workspace_root: &Path, member_path: &Path) -> PathBuf {
    if member_path.is_absolute() {
        return member_path.to_path_buf();
    }
    let mut resolved =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut prefix_is_canonical = true;
    for component in member_path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if prefix_is_canonical => {
                resolved.pop();
            }
            other => {
                prefix_is_canonical = false;
                resolved.push(other);
            }
        }
    }
    resolved
}

/// Refuse a launch whose manifest declares a member that was never cloned.
///
/// platform#262: the Neura manifest declares its `frontend` member at
/// `../neura-frontend`, and with that sibling absent `stack up --hosted
/// modal --dry-run --json` exited 0 with no warning at all, while the real
/// launch died at `hosted_sidecar_failed` (`FileNotFoundError: local dir
/// .../neura-frontend does not exist`) **after** the sandbox had been
/// created and billed. A dry run that says nothing cannot be the preflight the
/// adoption doc sends agents to.
///
/// This reads the manifest and stats a directory, so it is cheap enough to run
/// before the environment is even resolved — which is what makes it fire
/// identically for `--dry-run`, for the hosted launch (before `hosted_runtime`
/// and before any sandbox exists) and for the local one (before any Docker
/// work).
///
/// Every declared member is checked, not only the ones the selected modes
/// happen to use, and every missing one is reported at once. The manifest
/// declares members as the shape of the workspace; an agent that has to
/// re-launch to discover the second missing checkout has been told half the
/// truth.
fn refuse_missing_workspace_members(context: &WorkspaceContext) -> Result<()> {
    let missing = context
        .config
        .members
        .iter()
        .map(|member| {
            (
                member,
                member_checkout_path(&context.workspace_root, &member.path),
            )
        })
        .filter(|(_, expected)| !expected.is_dir())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    let described = missing
        .iter()
        .map(|(member, expected)| {
            format!(
                "`{}` declares path `{}`, which is not a directory at {}",
                member.name,
                member.path.display(),
                expected.display()
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    // Every `repo` goes through the redactor: a manifest may name an https
    // remote, and a global `url.insteadOf` rule that embeds a token in one is a
    // real configuration on these machines.
    let clones = missing
        .iter()
        .map(|(member, expected)| {
            format!(
                "`{}` to {}",
                crate::git::redact_repository(&member.repo),
                expected.display()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(StackErrorCode::WorkspaceMemberMissing
        .error(format!(
            "the workspace manifest declares {} member checkout(s) that do not exist: {described}",
            missing.len()
        ))
        .with_suggestion(format!(
            "Clone {clones}, or correct the `path` of each in `repobox.workspace.yml`, then retry."
        )))
}

impl WorkspaceContext {
    /// Discover and load the nearest workspace manifest at or above `start`.
    pub fn load(start: &Path) -> Result<Self> {
        let manifest_path = workspace::discover(start).ok_or_else(|| {
            StackErrorCode::WorkspaceManifestNotFound.error(format!(
                "no {} exists at or above {}",
                workspace::WORKSPACE_FILE_NAME,
                start.display()
            ))
        })?;
        let workspace_root = manifest_path
            .parent()
            .expect("a workspace manifest has a parent")
            .to_path_buf();
        let config = WorkspaceConfig::load(&manifest_path).map_err(|error| {
            if error.code == "workspace_read_failed" {
                error
            } else {
                StackErrorCode::WorkspaceManifestInvalid.error(error.message)
            }
        })?;

        Ok(Self {
            workspace_root,
            manifest_path,
            config,
            paths: RepoboxPaths::discover()?,
        })
    }
}

pub(crate) async fn agent_runtime_instances(repository: &Path) -> Result<Vec<serde_json::Value>> {
    if workspace::discover(repository).is_none() {
        return Ok(Vec::new());
    }
    let context = WorkspaceContext::load(repository)?;
    let explicit_environment = env::var("REPOBOX_ENV")
        .ok()
        .filter(|value| !value.is_empty());
    let environment = match explicit_environment {
        Some(environment) => selected_environment(repository, Some(&environment), true).await?,
        None => crate::git::current_environment(repository)
            .await
            .unwrap_or_else(|_| context.config.data.base_environment.clone()),
    };
    let selections = ModeSelections {
        flags: BTreeMap::new(),
        env: environment_mode_selections_from_os()?,
    };
    let table = resolve_modes(&context.config, &environment, &selections, false)?;
    runtime_group_descriptors(&context, &table)
}

fn runtime_group_descriptors(
    context: &WorkspaceContext,
    table: &BindingTable,
) -> Result<Vec<serde_json::Value>> {
    let mut instances = Vec::new();
    let compose_services = table
        .bindings
        .iter()
        .filter(|binding| {
            binding.wire.kind == BindingKind::State
                && binding.wire.mode == BindingMode::Local
                && table.reachability.local_states.contains(&binding.wire.name)
        })
        .map(|binding| binding.wire.name.clone())
        .collect::<Vec<_>>();
    if !compose_services.is_empty() {
        instances.push(serde_json::json!({
            "name": provider_branch_name(context.config.workspace.id, &table.environment)?,
            "member": table.workspace,
            "driver": "compose",
            "services": compose_services,
            "cleanup_authority": "prepared_and_fsynced_before_start",
        }));
    }
    instances.extend(
        table
            .bindings
            .iter()
            .filter(|binding| {
                binding.wire.kind == BindingKind::Code
                    && binding.wire.mode == BindingMode::Local
                    && table.reachability.contains(&binding.wire.name)
            })
            .map(|binding| {
                serde_json::json!({
                    "name": binding.wire.name,
                    "member": binding.wire.member,
                    "driver": "native",
                    "services": [binding.wire.name.clone()],
                    "cleanup_authority": "durable_native_endpoint",
                })
            }),
    );
    Ok(instances)
}

const HOSTED_MODAL_COMPUTE_WARNING: &str =
    "compute is the Modal sandbox, not this laptop and not live preprod processes";

/// Resolve `--runtime`, the `--hosted modal` alias and the manifest default
/// into one runtime, after clap parse and before flag validation.
///
/// Every refusal here is argv arithmetic plus the manifest, so it needs no
/// state and costs nothing: naming two runtimes, mixing a runtime with
/// leftover `--hosted BINDING`, colliding with a workspace binding of the
/// runtime's own name, and the share/shared-Postgres postures a cloud sandbox
/// cannot serve. Only the record-vs-record exclusion (§3.5) happens later,
/// because only that one has to read the disk.
pub(crate) fn take_hosted_runtime(
    config: &WorkspaceConfig,
    args: &mut StackUpArgs,
    output: &Output,
) -> Result<Option<RuntimeSelector>> {
    let manifest_default = config.runtime.as_ref().map(|runtime| runtime.default);
    let resolved = resolve_runtime(args.runtime, &args.hosted, manifest_default)?;
    args.hosted = resolved.remaining_hosted;
    if resolved.alias_used {
        report_hosted_runtime_alias_deprecation(output);
    }
    let selection = resolved.runtime.hosted();
    let Some(hosted) = selection else {
        if !args.hosted.is_empty() {
            return Err(StackErrorCode::HostedRuntimeRequired.error(format!(
                "`--hosted {}` requires a hosted runtime; pass `--runtime modal` for the whole-stack Modal runtime",
                args.hosted.join(", ")
            )));
        }
        return Ok(selection);
    };
    let name = hosted.as_str();
    if !args.hosted.is_empty() {
        return Err(StackErrorCode::HostedRuntimeMixedWithBindings.error(format!(
            "`--runtime {name}` cannot be combined with leftover `--hosted` binding(s): {}; one sandbox per stack cannot be shared with a binding",
            args.hosted.join(", ")
        )));
    }
    if config.bindings.contains_key(name) || config.state.contains_key(name) {
        return Err(StackErrorCode::HostedRuntimeNameCollidesWithBinding.error(format!(
            "workspace binding named `{name}` collides with the `--runtime {name}` whole-stack runtime selector"
        )));
    }
    if args.share.is_some() {
        return Err(StackErrorCode::HostedShareUnsupported.error(format!(
            "`--runtime {name}` cannot be combined with `--share`; {} already publishes encrypted tunnels",
            hosted.display_name()
        )));
    }
    if postgres_would_be_shared(config, args) {
        return Err(StackErrorCode::HostedSharedPostgresRefused.error(format!(
            "`--runtime {name}` refuses shared Postgres (explicit `--shared postgres` or manifest default)"
        )));
    }
    // A build with no driver for the named runtime must say so rather than
    // fall through to another provider's launch path or invent a plan for a
    // sandbox nothing can create. Refused at parse time, so no `--dry-run`
    // ever previews it either.
    if !HOSTED_RUNTIME_DRIVERS.contains(&name) {
        return Err(StackErrorCode::HostedRuntimeUnknown.error(format!(
            "`--runtime {name}` names a hosted runtime this build has no driver for; it drives {}",
            HOSTED_RUNTIME_DRIVERS.join(", ")
        )));
    }
    // The credential, by name and at parse time. A `--dry-run` that previewed
    // a Daytona plan and then failed on a 401 the first time it was run would
    // have told the operator nothing about which variable to export.
    if hosted == RuntimeSelector::Daytona {
        DaytonaRuntime::require_api_key()?;
    }
    Ok(selection)
}

/// Report `--hosted modal` as deprecated, once per process.
///
/// Once, because the alias is a repeatable flag *and* the runtime is resolved
/// twice on the way to a launch — once to route the command, once to run it —
/// and a deprecation an agent sees three times for one argv teaches it that
/// the notice is noise. It is emitted before every refusal this function can
/// raise, so an operator whose aliased argv is rejected for an unrelated
/// reason still learns the spelling has moved.
fn report_hosted_runtime_alias_deprecation(output: &Output) {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if REPORTED.swap(true, Ordering::Relaxed) {
        return;
    }
    output.diagnostic(
        "hosted_runtime_alias_deprecated",
        &serde_json::json!({
            "deprecated": "--hosted modal",
            "replacement": "--runtime modal",
            "runtime": RuntimeSelector::Modal.as_str(),
        }),
        "`--hosted modal` is deprecated; use `--runtime modal`. Behaviour is unchanged.",
    );
}

/// Hosted providers this build can actually drive.
///
/// The list a refusal reads from, not a compile-time assumption, so the
/// grammar and the driver set can never disagree.
const HOSTED_RUNTIME_DRIVERS: &[&str] = &["modal", "daytona"];

/// Every hosted record this workspace and environment holds, across providers.
///
/// Discovery must read every provider's directory: asking one runtime for its
/// records answers only about that runtime, which is how a second provider's
/// live, billed sandbox would become invisible to `status`, `url` and `down`.
fn hosted_records_for(context: &WorkspaceContext, environment: &str) -> Result<Vec<HostedRecord>> {
    repobox_runtime_hosted::record::list_records(
        &context.paths,
        context.config.workspace.id,
        environment,
    )
}

/// The hosted runtimes this build can drive for one workspace and environment.
///
/// Action is dispatched on a record's own `provider` and never on argv:
/// `stack status` in a checkout whose last launch was Modal must answer about
/// that Modal sandbox whatever the manifest now defaults to. A record naming a
/// provider that is not in here is refused with `hosted_runtime_unknown` — it
/// still describes a sandbox somebody is paying for, and hiding it is the
/// orphan class ADR 0001 §9 exists to prevent.
fn hosted_runtimes(context: &WorkspaceContext, environment: &str) -> HostedRuntimeRegistry {
    HostedRuntimeRegistry::new(vec![
        Box::new(ModalRuntime::for_workspace(
            context.workspace_root.clone(),
            context.config.workspace.id,
            environment,
            context.paths.clone(),
            // A read verb answers about a sandbox that already exists, so it
            // takes the fallback cascade and validates nothing: a frontend
            // worktree moved since the launch must not stop `stack down`.
            hosted_roots(context, None).frontend,
        )),
        Box::new(DaytonaRuntime::for_workspace(
            context.workspace_root.clone(),
            context.config.workspace.id,
            environment,
            context.paths.clone(),
        )),
    ])
}

const HOSTED_SECRET_BUNDLE_FILE_ENV: &str = "REPOBOX_MODAL_SECRET_BUNDLE_FILE";

/// Serialize the hosted write verbs for one workspace environment.
///
/// `stack sync` and `stack restart` both read the launch record, change what is
/// inside the sandbox, and write the record back. Run concurrently they
/// interleave: two syncs apply bundles built from different snapshots and the
/// loser's `synced_commits` survives, so the next thin bundle names a
/// prerequisite the sandbox does not hold and the apply fails for a reason that
/// points at neither caller. `--restart` makes that window much wider — a sync
/// is seconds, a sync that rebuilds the frontend is two minutes — so the two
/// verbs now take a flock keyed on this environment's hosted record directory
/// and hold it across the whole read-change-write path.
///
/// `stack up` is deliberately NOT in here. It holds the checkout lock for the
/// whole launch, which is the coarser guard, and adding a second one would make
/// a launch and a sync deadlock-prone for no gain. What remains open, and is
/// the honest residual: a launch from a DIFFERENT checkout against the same
/// environment is serialized by neither. `refuse_launch_over_hosted_sandbox`
/// already refuses the common shape of that.
///
/// A five-second timeout, the same one the local stack lock uses: waiting
/// longer for a two-minute restart would look like a hang, and the refusal
/// names the verb to retry.
fn hosted_write_reservation(
    context: &WorkspaceContext,
    environment: &str,
) -> Result<StackStateReservation> {
    let dir = repobox_runtime_hosted::record::record_dir(
        &context.paths,
        repobox_runtime_daytona::PROVIDER,
        context.config.workspace.id,
        environment,
    );
    // `acquire_named` locks a sibling of the path it is handed, so it is given
    // a name inside the directory rather than the directory itself.
    StackStateReservation::acquire_named(
        &dir.join("record"),
        "hosted-write.lock",
        "hosted write lock",
        STACK_LOCK_TIMEOUT,
    )
}

/// One `DaytonaRuntime` for this workspace environment.
pub(crate) fn daytona_runtime(context: &WorkspaceContext, environment: &str) -> DaytonaRuntime {
    DaytonaRuntime::for_workspace(
        context.workspace_root.clone(),
        context.config.workspace.id,
        environment,
        context.paths.clone(),
    )
}

/// The Daytona record `stack sync` writes into, with its path.
///
/// Its own reader rather than `hosted_record_for`, because a sync must write
/// the record back and that needs the path the record was read from. Naming a
/// provider here is deliberate and is not a dispatch-on-argv: only Daytona has
/// a sandbox whose filesystem survives to be re-synced.
fn daytona_sync_target(
    context: &WorkspaceContext,
    environment: &str,
) -> Result<(PathBuf, HostedRecord)> {
    let mut records = repobox_runtime_hosted::record::list_hosted_records(
        &context.paths,
        repobox_runtime_daytona::PROVIDER,
        context.config.workspace.id,
        environment,
    )?
    .into_iter()
    .filter(|(_, _, record)| hosted_record_proves_a_sandbox(record))
    .collect::<Vec<_>>();
    records.sort_by_key(|(_, _, record)| std::cmp::Reverse(record.launched_at));
    records
        .into_iter()
        .next()
        .map(|(_, path, record)| (path, record))
        .ok_or_else(|| {
            StackErrorCode::StackNotRunning.error(format!(
                "no Daytona sandbox is recorded for `{environment}` on this machine, so there is nothing to sync into"
            ))
        })
}

/// Refuse a `--runtime` that is not the one the record names.
///
/// Refused rather than ignored, and refused rather than used to *choose*: a
/// write verb dispatches on the record's own provider, so an argument naming a
/// different runtime is a statement about this sandbox that is wrong, and
/// accepting it silently would report a Modal sandbox as synced.
fn refuse_sync_under_another_runtime(
    requested: Option<RuntimeSelector>,
    record: &HostedRecord,
) -> Result<()> {
    if record.provider != repobox_runtime_daytona::PROVIDER {
        return Err(StackErrorCode::HostedOperationUnsupported.error(format!(
            "`repobox stack sync` re-stages the host worktrees into a sandbox whose filesystem persists; the launch recorded for this environment is a `{provider}` one, which bakes its checkout into an image instead",
            provider = record.provider
        )));
    }
    match requested {
        None | Some(RuntimeSelector::Daytona) => Ok(()),
        Some(other) => Err(StackErrorCode::HostedOperationUnsupported.error(format!(
            "`--runtime {other}` was named but this environment's launch record is a `{provider}` one; `repobox stack sync` dispatches on the record and never launches a second sandbox",
            other = other.as_str(),
            provider = record.provider
        ))),
    }
}

/// Run the sync, streaming each plan and each apply as it happens.
///
/// The events go out through this one closure so `hosted_sync_plan` reaches an
/// agent *before* the upload it describes rather than after it: on a first
/// boot that is a 46 MiB wait, and a progress line that arrives at the end is
/// not progress.
async fn hosted_daytona_sync(
    output: &Output,
    runtime: &DaytonaRuntime,
    record: &mut HostedRecord,
    record_path: &Path,
    roots: &HostedRoots,
    dry_run: bool,
) -> Result<repobox_runtime_daytona::sync::SyncReport> {
    let mut emit = |event: &str, value: serde_json::Value| output.stream(event, &value);
    runtime
        .sync_worktrees(record, record_path, roots, dry_run, &mut emit)
        .await
}

/// The one object both `stack up` and `stack sync` report the sync with.
fn sync_summary(
    report: &repobox_runtime_daytona::sync::SyncReport,
    dry_run: bool,
    restarted: &[serde_json::Value],
) -> serde_json::Value {
    serde_json::json!({
        "dry_run": dry_run,
        "applied": report
            .applied
            .iter()
            .map(|repo| serde_json::json!({
                "repo": repo.name,
                "head": repo.head,
                "mode": repo.mode,
                "shape": repobox_runtime_daytona::sync::shape_token(repo.shape),
                "bytes": repo.bytes,
                "elapsed_ms": repo.elapsed_ms,
                "retried_standalone": repo.retried_standalone,
            }))
            .collect::<Vec<_>>(),
        "unchanged": report.unchanged,
        "npmrc_uploaded": report.npmrc_uploaded,
        // Always present, empty when `--restart` was not asked for, so an
        // agent reads one shape: `[]` says nothing was restarted, and a
        // missing key would make "not asked" and "asked and nothing changed"
        // indistinguishable.
        "restarted": restarted,
    })
}

/// The services a sync's applied roots invalidated, in the order the supervisor
/// starts them.
///
/// Deduplicated: a sync that applied both the checkout and the harness worktree
/// invalidates the api and the worker once, not twice. A root that was already
/// at the synced commit contributes nothing, which is what makes `--restart`
/// cheap on a sync that changed only the frontend.
fn restart_targets_for_sync(
    report: &repobox_runtime_daytona::sync::SyncReport,
) -> Vec<RestartTarget> {
    let mut targets = report
        .applied
        .iter()
        .flat_map(|repo| RestartTarget::for_synced_repo(&repo.name))
        .copied()
        .collect::<Vec<_>>();
    targets.sort_unstable_by_key(|target| match target {
        RestartTarget::Api => 0,
        RestartTarget::Worker => 1,
        RestartTarget::Frontend => 2,
        RestartTarget::All => 3,
    });
    targets.dedup();
    targets
}

/// Create the worktree's Daytona sandbox, or resume the one it already has,
/// stage all three worktrees into it, and start the certified supervisor.
///
/// The ordering is the whole design and every step of it is a refusal that
/// should happen before the one after it costs something:
///
/// 1. the start-script contract, read **host-side** off the worktree, so a
///    checkout that cannot honour `NEURA_HARNESS_SDK_PATH` is refused at
///    second zero rather than forty minutes into a boot that was quietly
///    installing the pinned tag instead;
/// 2. the secret bundle, before the create, because a failed Infisical read
///    must not leave a billed sandbox behind;
/// 3. create or resume, then the sync — a launch that reported success while
///    the sandbox still held last week's checkout would be worse than one that
///    failed, since the preview hostname answers either way and only the sha
///    says which;
/// 4. the dump, for `--data clone` only, verified on the host;
/// 5. the preview URLs, which are what the supervisor is told its own public
///    origins are;
/// 6. the supervisor, in a session this launch names and records.
///
/// Readiness is the next increment's; this one leaves the stack booting.
async fn launch_hosted_daytona(
    output: &Output,
    context: &WorkspaceContext,
    table: &BindingTable,
    options: &DaytonaLaunchOptions,
    cancellation: &OperationCancellation,
) -> Result<()> {
    // Reported before the sandbox exists, and reported whether or not this
    // build acts on any of it: an agent that passed `--data clone` needs to
    // read back what the launch understood, not infer it from a boot that has
    // not been written yet.
    output.stream("hosted_launch_options", &options.event())?;
    // `--public` against a sandbox that already exists is a request this
    // runtime cannot honour, and the honest answer is a refusal rather than a
    // quiet downgrade. `public` is a create-time parameter with no
    // `set_public`, so a resume keeps whatever the create recorded — and the
    // announcement below used to be emitted before anything knew which of the
    // two was happening, so `stack up --public` over an existing private
    // sandbox promised public access and then contradicted itself two events
    // later with `"public": false`.
    refuse_public_over_existing_private_sandbox(
        &daytona_runtime(context, &table.environment),
        options.public,
    )?;
    // `--data clone` cannot work without the six R2 keys, and that is knowable
    // here — before a sandbox exists, before three worktrees are staged into
    // it, and before the checkout lock is taken. The live run that found this
    // was refused after all three, with the sandbox left running.
    let r2_keys = if matches!(options.data, HostedDataMode::Clone) {
        let (resolved, vault_read) = hosted_daytona_r2_keys(context, cancellation).await?;
        let missing = repobox_runtime_daytona::dump::missing_r2_names(&resolved);
        if !missing.is_empty() {
            return Err(repobox_runtime_daytona::dump::r2_keys_unavailable(
                &missing,
                &context.config.data.base_environment,
                &vault_read,
            ));
        }
        output.stream(
            "hosted_data_dump_keys",
            // Names only, and the count. The values are a bucket-scoped
            // credential with read and write over every tenant of a shared
            // bucket, which is why they travel to one child process and
            // nowhere else.
            &serde_json::json!({
                "names": resolved.keys().collect::<Vec<_>>(),
                "count": resolved.len(),
                "source_env": context.config.data.base_environment,
            }),
        )?;
        resolved
    } else {
        BTreeMap::new()
    };
    // Announced BEFORE the create, because the create is what makes it true
    // and nothing afterwards can undo it: the Daytona SDK has no `set_public`,
    // so a public sandbox is un-published by deleting it and making another.
    // Reached only when a create is what will happen, per the refusal above.
    if options.public {
        output.stream(
            "hosted_preview_public",
            &serde_json::json!({
                "public": true,
                "ports": repobox_runtime_daytona::lifecycle::STANDARD_PORTS,
                "reversible": false,
                "message": "every published port answers with no credential at all, to anybody who knows the sandbox id; this is create-time and irreversible, so a sandbox is made private again only by `repobox stack down --delete` and a fresh launch",
            }),
        )?;
    }
    // Host-side, on the worktree, before a single control-plane call: the
    // whole value of the marker is that it answers now instead of after a
    // 46 MiB sync and a cold boot.
    let start_contract = ensure_start_contract(&options.roots.checkout)?;
    // The composition this launch will hand the supervisor, including the data
    // provenance `from_db_mode` cannot know about — Modal bakes no dump, so it
    // pins `seed`; a runtime that stages one says so here.
    let contract =
        hosted_supervisor_contract(table).with_data_mode(options.data.supervisor_token());
    // Read before the create. An Infisical failure after a sandbox exists is a
    // billed sandbox nobody asked for.
    let bundle = hosted_secret_bundle(context, cancellation).await?;
    let runtime = daytona_runtime(context, &table.environment).with_public(options.public);
    let preflight = runtime.preflight().await?;
    // Streamed even when it is `null`: "the quota could not be read" is a
    // fact an agent acts on differently from "the quota was not looked at".
    output.stream(
        "hosted_quota",
        &serde_json::json!({ "quota": preflight.quota_json() }),
    )?;
    let launch = runtime.launch_or_resume(preflight).await?;
    output.stream(
        "hosted_runtime",
        &serde_json::json!({
            "provider": repobox_runtime_daytona::PROVIDER,
            "sandbox_id": launch.record.sandbox_id,
            "sandbox_name": launch.record.sandbox_name,
            "workspace_id": launch.record.workspace_id,
            "host_id": launch.record.host_id,
            "snapshot": launch.snapshot,
            // Reported rather than smoothed over: a resume keeps the sandbox's
            // filesystem and its hostname, and a create does not.
            "resumed": launch.resumed,
            "public": launch.record.public,
        }),
    )?;
    for (port, host) in &launch.record.preview_hosts {
        output.stream(
            "hosted_preview_host",
            &serde_json::json!({ "port": port, "host": host }),
        )?;
    }
    // The sync runs here, immediately after the sandbox is running and before
    // anything claims a stack exists. A launch that reported success and left
    // the sandbox holding last week's checkout is worse than one that failed:
    // the preview hostname answers either way, and only the sha says which.
    let mut record = launch.record.clone();
    // Stamped before the sync, which is what persists the record: `stack sync`
    // re-stages from here, and the harness root in particular can be
    // recovered from nowhere else.
    record.frontend_root = Some(options.roots.frontend.clone());
    record.harness_root.clone_from(&options.roots.harness);
    let sync = hosted_daytona_sync(
        output,
        &runtime,
        &mut record,
        &launch.record_path,
        &options.roots,
        false,
    )
    .await?;
    // A launch has nothing to restart: the supervisor has not started yet, and
    // the boot below is what makes every root live for the first time.
    output.stream("hosted_sync_summary", &sync_summary(&sync, false, &[]))?;
    // `--data clone` only. The credential never enters the sandbox: the host
    // resolves `latest.json`, verifies the sha256 against the manifest, and
    // uploads the dump and its eight-key meta file. `--data seed` skips it
    // entirely, and the supervisor's own refusal for a missing dump is the
    // backstop rather than the mechanism.
    if contract.needs_staged_dump() {
        let dump = repobox_runtime_daytona::fetch_dump(
            &daytona_sandbox_id(&record)?,
            &context.config.data.base_environment,
            repobox_runtime_daytona::dump::DEFAULT_REMOTE_DIR,
            &r2_keys,
        )
        .await?;
        output.stream("hosted_data_dump", &dump.to_json())?;
    }
    // The supervisor is told its own public origins rather than left to poll
    // `/tmp/public-url` for 120 seconds, which is the whole reason the hostname
    // being derivable before the boot matters. The signed URLs minted in the
    // same call are what a caller actually opens.
    let previews = runtime
        .preview_urls(
            &record,
            &repobox_runtime_daytona::lifecycle::STANDARD_PORTS,
            repobox_runtime_daytona::preview::DEFAULT_EXPIRES_SECONDS,
        )
        .await?;
    let boot = daytona_boot_contract(options, &previews, launch.created)?;
    let mut control = supervisor_control_env(&contract);
    control.extend(boot_control_env(&boot));
    let sandbox_env = compose_sandbox_env(&bundle.variables, &control)?;
    let seed_role = seed_role_for_checkout(&options.roots.checkout);
    output.stream(
        "hosted_supervisor_contract",
        &hosted_supervisor_contract_event(
            &contract,
            seed_role,
            &control.keys().cloned().collect::<Vec<_>>(),
            true,
        ),
    )?;
    output.stream(
        "hosted_boot_plan",
        &hosted_boot_plan_event(options, &boot, &previews, start_contract, &sandbox_env),
    )?;
    // Written as late as possible and unlinked by the guard on every path out,
    // including the sidecar's own read, which unlinks it too.
    let secret_file = repobox_runtime_hosted::secrets::HostedSecretFile::write(
        &context.paths,
        repobox_runtime_daytona::PROVIDER,
        &launch.launch_id,
        &sandbox_env,
    )?;
    let session_id = repobox_runtime_daytona::boot_session_id(&launch.launch_id);
    let started = repobox_runtime_daytona::supervisor_start(
        &daytona_sandbox_id(&record)?,
        &session_id,
        Some(secret_file.path()),
    )
    .await?;
    secret_file.remove();
    // Recorded only after the start returned both ids, so a record that names
    // a session is a record whose session exists — which is what the readiness
    // gate's supervisor axis and every later `stack status` read.
    record.boot_session_id = Some(started.session_id.clone());
    record.boot_command_id = Some(started.command_id.clone());
    // The contract THIS supervisor booted from, recorded beside the session it
    // booted in. A later restart reads it instead of the checkout's marker: the
    // checkout advances while the sandbox keeps running the supervisor it
    // started with, and that older supervisor wrote none of the relaunch
    // snippets a restart re-executes.
    record.start_contract = Some(start_contract);
    repobox_runtime_modal::write_hosted_record(&launch.record_path, &record)?;
    output.stream("hosted_supervisor_started", &started.to_json())?;
    let readiness = gate_hosted_daytona_readiness(
        output,
        &runtime,
        &mut record,
        &launch.record_path,
        &previews,
        cancellation,
    )
    .await?;
    // After readiness, not before it: `computer_use.start()` competes with a
    // cold `bun run build` for the same four cores, and a desktop that came up
    // first would slow the thing somebody is actually waiting for. A desktop
    // that refuses is a warning and never a failed launch — the stack is up.
    let desktop = if options.desktop {
        match hosted_daytona_desktop(output, &runtime, &record).await {
            Ok(desktop) => desktop,
            Err(error) => {
                output.stream(
                    "hosted_desktop_unavailable",
                    &serde_json::json!({ "code": error.code, "message": error.message }),
                )?;
                None
            }
        }
    } else {
        None
    };
    let mut table = table.clone();
    table.hosted_runtime_observed = Some(hosted_runtime_info_from_record(&record, readiness));
    let table = &table;
    output.stream(
        "hosted_stack_ready",
        &hosted_daytona_ready_event(&record, &previews, desktop.as_ref()),
    )?;
    let mut result = stack_plan(context, table, "up", Vec::new(), None);
    if launch.record.public {
        result.warnings.push(StackWarning {
            code: "hosted_preview_public".to_owned(),
            message: "this sandbox's preview URLs answer with no credential: every published port is reachable by anybody who knows the sandbox id, and the database inside it holds preprod-derived data".to_owned(),
            suggestion: Some(
                "`public` is create-time and the Daytona SDK has no `set_public`, so to make it private run `repobox stack down --delete` and launch again without `--public`".to_owned(),
            ),
        });
    }

    output.stream_mutation(
        &result,
        Some("repobox stack down".to_owned()),
        Some("stop the Daytona sandbox, keeping its filesystem and hostname".to_owned()),
    )
}

/// Prove the Daytona stack is serving before `stack up` may report success.
///
/// Three differences from Modal's gate, all of them forced by the fact that
/// here the supervisor and the sandbox are different objects.
///
/// **The legs probe signed URLs, not the standard hostname.** A private
/// sandbox's standard host refuses a scripted request, and the credential that
/// would open it is sandbox-wide — it authenticates the web terminal and the
/// toolbox API, so holding one for a 45-minute budget is holding a root shell
/// for 45 minutes. A signed URL is port-scoped and bare-fetchable, so the gate
/// carries no credential at all beyond the one already in the URL it was
/// handed. On a `--public` sandbox the standard host is used, because it works
/// and it does not expire.
///
/// **Three legs, not two.** `/sign-in` is gated as well as `/api-health`,
/// because release admission short-circuits exactly that path: a stamp
/// mismatch leaves a sandbox answering 200 on one and 503 on the other
/// forever, and calling that ready is a URL that never loads.
///
/// **The supervisor axis rides the liveness poll.** A `started` sandbox whose
/// boot session exited is `hosted_supervisor_exited` at the first poll rather
/// than at the end of the budget, and the message carries the tail of the
/// supervisor's own log — which is the thing that actually says why.
async fn gate_hosted_daytona_readiness(
    output: &Output,
    runtime: &DaytonaRuntime,
    record: &mut HostedRecord,
    record_path: &Path,
    previews: &repobox_runtime_daytona::PreviewSet,
    cancellation: &OperationCancellation,
) -> Result<HostedReadiness> {
    if repobox_runtime_modal::gate_skipped_by_environment() {
        return Ok(HostedReadiness::NotChecked);
    }
    gate_hosted_daytona_legs(
        output,
        runtime,
        record,
        record_path,
        previews,
        &[
            (ReadyLeg::Gateway, 8080),
            (ReadyLeg::Frontend, 8080),
            (ReadyLeg::Minio, 9000),
        ],
        cancellation,
    )
    .await?;
    Ok(HostedReadiness::Ready)
}

/// Wait for a named set of readiness legs to serve.
///
/// Split out of [`gate_hosted_daytona_readiness`] rather than duplicated
/// because a restart proves the *same* thing about a *subset*: after a
/// frontend rebuild `/sign-in` is exactly the leg that can come back 503
/// forever on a stamp mismatch, and a restart that reported success without
/// re-probing it would be the bug this whole verb exists to avoid. One
/// implementation means a leg can never be gated at launch and skipped at
/// restart.
async fn gate_hosted_daytona_legs(
    output: &Output,
    runtime: &DaytonaRuntime,
    record: &mut HostedRecord,
    record_path: &Path,
    previews: &repobox_runtime_daytona::PreviewSet,
    legs: &[(ReadyLeg, u16)],
    cancellation: &OperationCancellation,
) -> Result<()> {
    // The operator's skip is honoured here rather than only at launch: a
    // restart's legs are a subset of the launch's, so a gate an operator turned
    // off for one and not the other would be a surprise in exactly the
    // environment that asked for neither.
    if repobox_runtime_modal::gate_skipped_by_environment() {
        return Ok(());
    }
    let budget = ReadyBudget::from_environment();
    let probe = ReadinessProbe::for_provider(budget.request_timeout, RuntimeSelector::Daytona)?;
    let gated = record.clone();
    let report = |liveness: &Liveness| {
        let _ = output.stream("hosted_liveness", &hosted_liveness_event(&gated, liveness));
    };
    let liveness = repobox_runtime_daytona::RecordedDaytonaLiveness::new(runtime, &gated, &report);
    let started = std::time::Instant::now();
    for &(leg, port) in legs {
        let Some(preview) = previews.get(port) else {
            continue;
        };
        let origin = preview.usable(previews.public);
        let budget = budget.remaining_after(started.elapsed());
        let waited = wait_until_ready(
            &probe,
            leg,
            origin,
            budget,
            Some(&liveness),
            |attempt, class| {
                cancellation.check()?;
                output.stream(
                    "hosted_not_ready",
                    &serde_json::json!({
                        "leg": leg.label(),
                        "path": leg.path(),
                        "http_class": class,
                        "attempt": attempt,
                    }),
                )
            },
        )
        .await;
        let attempts = match waited {
            Ok(attempts) => attempts,
            Err(error) => return Err(explain_daytona_boot_failure(runtime, record, error).await),
        };
        output.stream(
            "hosted_ready",
            &serde_json::json!({
                "leg": leg.label(),
                "path": leg.path(),
                "http_class": "200",
                "attempt": attempts,
            }),
        )?;
        if leg == ReadyLeg::Gateway {
            mark_hosted_record_ready(record_path, record)?;
        }
    }
    Ok(())
}

/// Refuse a `--runtime` on `stack restart` that is not the one the record
/// names.
///
/// The provider half of [`refuse_sync_under_another_runtime`] has no analogue
/// here: a Modal record never reaches this function, because the dispatcher
/// sends it to [`refuse_hosted_restart`], which explains Modal's own reason.
/// What is left is the argument, and it is refused rather than ignored for the
/// same reason sync refuses it — it is a statement about this sandbox that is
/// wrong.
fn refuse_restart_under_another_runtime(
    requested: Option<RuntimeSelector>,
    record: &HostedRecord,
) -> Result<()> {
    match requested {
        None | Some(RuntimeSelector::Daytona) => Ok(()),
        Some(other) => Err(StackErrorCode::HostedOperationUnsupported.error(format!(
            "`--runtime {other}` was named but this environment's launch record is a `{provider}` one; `repobox stack restart` dispatches on the record and never launches a second sandbox",
            other = other.as_str(),
            provider = record.provider
        ))),
    }
}

/// Refuse a restart whose RUNNING supervisor wrote no relaunch snippets.
///
/// The record's `start_contract` is the only evidence that answers the question
/// being asked, and the host checkout is not a proxy for it: a sandbox keeps
/// running the supervisor it booted with after the checkout advances, so
/// gating on the checkout alone would pass, upload, and only then fail inside
/// the sandbox — precisely the pre-upload refusal this promises not to skip.
///
/// A record carrying no `start_contract` at all is refused too, and this is a
/// deliberate reversal of the first attempt, which fell back to the checkout's
/// marker so as not to refuse every pre-existing sandbox. That fallback was
/// optimistic in exactly the case where it is wrong: every record without the
/// field was written before this verb existed, and the restart script it would
/// have to run did not exist in platform either, so the supervisor those
/// sandboxes are running is a pre-restart one and the fallback says "go ahead"
/// for all of them. Refusing costs one `stack up`, which **resumes** the same
/// sandbox — filesystem, database and hostnames intact — re-runs the supervisor
/// over it, and stamps the record. The optimistic path cost a 46 MiB upload and
/// a failure inside the sandbox for the same outcome.
///
/// `checkout` is still taken and still read: it is what produces the message
/// that names a revision when the record has none to name.
fn ensure_restart_contract_for(record: &HostedRecord, checkout: &Path) -> Result<u32> {
    let refuse = |observed: String, remedy: &'static str| {
        StackErrorCode::HostedStartScriptIncompatible
            .error(format!(
                "this sandbox predates the restart contract; `repobox stack up --runtime daytona` once instead: the sandbox `{name}` {observed}, and a restart needs a supervisor booted at `# repobox-start-contract: {REQUIRED_RESTART_CONTRACT}` or later. Updating the checkout does not update the supervisor already running in the sandbox, and a resume re-runs it over the same filesystem without losing the database.",
                name = record.sandbox_name,
            ))
            .with_suggestion(remedy)
    };
    match record.start_contract {
        Some(booted) if booted >= REQUIRED_RESTART_CONTRACT => Ok(booted),
        Some(booted) => Err(refuse(
            format!("is RUNNING a supervisor booted at `# repobox-start-contract: {booted}`"),
            "Run `repobox stack up --runtime daytona` once against a checkout at or after the platform change that adds `scripts/modal_neura_restart.sh`: that RESUMES this sandbox rather than replacing it, re-runs the supervisor over the same filesystem and database, and writes the relaunch snippets a restart re-executes.",
        )),
        None => Err(refuse(
            format!(
                "was launched before repobox recorded which supervisor contract it booted, so what it is running cannot be proven (this checkout stamps `{observed}`, which says nothing about a sandbox that was already up)",
                observed = start_contract_revision(
                    &std::fs::read_to_string(checkout.join(HOSTED_START_SCRIPT))
                        .unwrap_or_default()
                )
                .map_or_else(|| "no marker".to_owned(), |found| found.to_string()),
            ),
            "Run `repobox stack up --runtime daytona` once: it RESUMES this sandbox rather than replacing it — the filesystem, the database and the preview hostnames all survive — re-runs the supervisor over it, and records the contract that boot used, after which restarts work against this same sandbox.",
        )),
    }
}

/// Resolve the service a caller named, or refuse it by name.
fn restart_target_for(token: Option<&str>) -> Result<RestartTarget> {
    let Some(token) = token else {
        // `all` rather than a usage refusal: an agent that has just synced
        // three roots wants every service it touched back, and the supervisor
        // orders them itself (api, worker, frontend).
        return Ok(RestartTarget::All);
    };
    RestartTarget::from_token(token).ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "cli_usage_error",
            format!(
                "`{token}` is not a service a Daytona sandbox runs; `repobox stack restart` takes one of {tokens}",
                tokens = RestartTarget::TOKENS.join(", ")
            ),
        )
        .with_suggestion(
            "Run `repobox stack restart all` to restart every service, or name one of frontend, api or worker; `repobox stack status --json` shows what is running.",
        )
    })
}

/// Restart one or more services inside the recorded Daytona sandbox and prove
/// the readiness legs they affect are serving again.
///
/// The script's own stdout is streamed as it arrives rather than buffered: a
/// frontend restart is a full Next build, and a progress line that shows up
/// after ninety seconds of silence is not progress. Each leg is then re-run
/// through the same gate `stack up` uses, because a rebuild is exactly what can
/// leave `/sign-in` answering 503 forever on a release-stamp mismatch.
async fn run_hosted_daytona_restarts(
    output: &Output,
    runtime: &DaytonaRuntime,
    record: &mut HostedRecord,
    record_path: &Path,
    targets: &[RestartTarget],
    cancellation: &OperationCancellation,
) -> Result<Vec<serde_json::Value>> {
    let sandbox_id = daytona_sandbox_id(record)?;
    // Minted once, on the first service that actually claims a leg. Restarting
    // the worker alone signs nothing: it binds no port, so a signed preview URL
    // would be a credential minted to probe nothing.
    let mut previews: Option<repobox_runtime_daytona::PreviewSet> = None;
    let mut restarted = Vec::new();
    for &target in targets {
        cancellation.check()?;
        output.stream(
            "hosted_restart_start",
            &serde_json::json!({
                "service": target.as_str(),
                "script": repobox_runtime_daytona::HOSTED_RESTART_SCRIPT,
                "sandbox_id": sandbox_id,
            }),
        )?;
        let frozen = record.clone();
        let mut sink = |stream: &str, line: &str| {
            // The same envelope `stack logs` streams, so one reader handles
            // both. A failed emit is dropped rather than propagated: losing a
            // progress line must not abort a restart that is already running
            // inside the sandbox.
            let _ = output.stream(
                "hosted_log",
                &serde_json::json!({
                    "binding": target.as_str(),
                    "source": "restart",
                    "stream": stream,
                    "line": line,
                }),
            );
        };
        let report = runtime
            .restart_in_sandbox(&frozen, &sandbox_id, target, &mut sink)
            .await?;
        let legs = target
            .legs()
            .iter()
            .map(|&leg| (leg, 8080_u16))
            .collect::<Vec<_>>();
        if !legs.is_empty() {
            if previews.is_none() {
                previews = Some(hosted_daytona_previews(runtime, record).await?);
            }
            let minted = previews.as_ref().expect("just minted");
            // Every leg this service claims must have somewhere to probe.
            // `gate_hosted_daytona_legs` SKIPS a leg whose port published no
            // preview, which is right for a launch — a composition may publish
            // no MinIO — and wrong here: a restart that skipped `/sign-in`
            // would report `hosted_restart_done` for a frontend nobody checked,
            // which is the class of false success this verb exists to remove.
            require_previews_for(target, &legs, minted)?;
            gate_hosted_daytona_legs(
                output,
                runtime,
                record,
                record_path,
                minted,
                &legs,
                cancellation,
            )
            .await?;
        }
        output.stream(
            "hosted_restart_done",
            &serde_json::json!({
                "service": target.as_str(),
                "elapsed_ms": report.elapsed_ms,
                "legs": target.legs().iter().map(|leg| leg.label()).collect::<Vec<_>>(),
            }),
        )?;
        restarted.push(serde_json::json!({
            "service": target.as_str(),
            "elapsed_ms": report.elapsed_ms,
            "legs": target.legs().iter().map(|leg| leg.label()).collect::<Vec<_>>(),
        }));
    }
    Ok(restarted)
}

/// Refuse a restart whose claimed legs have no preview to probe.
///
/// Raised before the wait rather than discovered as a silent skip inside it.
/// The message names the ports that WERE published, because "8080 is missing"
/// and "nothing was published at all" send an operator to different places.
fn require_previews_for(
    target: RestartTarget,
    legs: &[(ReadyLeg, u16)],
    previews: &repobox_runtime_daytona::PreviewSet,
) -> Result<()> {
    let missing = legs
        .iter()
        .filter(|(_, port)| previews.get(*port).is_none())
        .map(|(leg, port)| format!("{} (:{port})", leg.label()))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(());
    }
    let published = previews
        .previews
        .iter()
        .map(|preview| preview.port.to_string())
        .collect::<Vec<_>>();
    Err(StackErrorCode::HostedPreviewUnavailable
        .exec_error(format!(
            "`{target}` came back but its readiness leg(s) {missing} have no published preview to probe, so nothing proves it is serving; Daytona published port(s) {published}",
            missing = missing.join(", "),
            published = if published.is_empty() {
                "none".to_owned()
            } else {
                published.join(", ")
            },
        )))
}

/// Mint the preview URLs the readiness legs probe.
///
/// Its own helper because a restart needs exactly what a launch needs and for
/// the same reason: a private sandbox's standard hostname refuses a scripted
/// request, so the legs run against freshly signed, port-scoped URLs.
async fn hosted_daytona_previews(
    runtime: &DaytonaRuntime,
    record: &HostedRecord,
) -> Result<repobox_runtime_daytona::PreviewSet> {
    runtime
        .preview_urls(
            record,
            &repobox_runtime_daytona::lifecycle::STANDARD_PORTS,
            repobox_runtime_daytona::preview::DEFAULT_EXPIRES_SECONDS,
        )
        .await
}

/// Refuse a restart into a sandbox that is not running.
///
/// Polled rather than read off the record, exactly as `stack sync` does: the
/// record says what the last launch believed, and a sandbox stopped since then
/// has a filesystem and a hostname but no processes to restart.
async fn require_running_daytona_sandbox(
    runtime: &DaytonaRuntime,
    record: &HostedRecord,
    verb: &str,
) -> Result<()> {
    let phase = runtime.sandbox_phase(record).await?;
    if phase != repobox_runtime_daytona::SandboxPhase::Running {
        return Err(StackErrorCode::HostedSandboxStopped.error(format!(
            "the Daytona sandbox `{name}` is `{phase}`, so there is nothing running for `{verb}` to restart; its filesystem and preview hostnames are intact",
            name = record.sandbox_name,
            phase = phase.as_str(),
        )));
    }
    Ok(())
}

/// `repobox stack restart` against the recorded Daytona sandbox.
async fn restart_hosted_daytona(
    context: &WorkspaceContext,
    output: &Output,
    cli: &Cli,
    environment: &str,
    requested_service: Option<&str>,
    requested_runtime: Option<RuntimeSelector>,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let _reservation = hosted_write_reservation(context, environment)?;
    let (record_path, mut record) = daytona_sync_target(context, environment)?;
    refuse_restart_under_another_runtime(requested_runtime, &record)?;
    let target = restart_target_for(requested_service)?;
    // The contract is checked against the HOST worktree, before anything is
    // sent: a supervisor that wrote no relaunch snippets has nothing to restart
    // from, and discovering that from a non-zero exit inside the sandbox costs
    // a round trip to say the same thing.
    let roots = hosted_sync_roots(context, &record);
    let contract = ensure_restart_contract_for(&record, &roots.checkout)?;
    if cli.dry_run {
        return output.mutation(
            "stack restart",
            &serde_json::json!({
                "dry_run": true,
                "runtime": repobox_runtime_daytona::PROVIDER,
                "service": target.as_str(),
                "start_contract": contract,
                "script": repobox_runtime_daytona::HOSTED_RESTART_SCRIPT,
                "legs": target.legs().iter().map(|leg| leg.label()).collect::<Vec<_>>(),
                "restarted": false,
            }),
            "Restart plan composed; no process in the sandbox was changed",
            None,
            None,
        );
    }
    let runtime = daytona_runtime(context, environment);
    require_running_daytona_sandbox(&runtime, &record, "repobox stack restart").await?;
    let restarted = run_hosted_daytona_restarts(
        output,
        &runtime,
        &mut record,
        &record_path,
        &[target],
        cancellation,
    )
    .await?;
    output.mutation(
        "stack restart",
        &serde_json::json!({
            "runtime": repobox_runtime_daytona::PROVIDER,
            "service": target.as_str(),
            "start_contract": contract,
            "restarted": restarted,
        }),
        "service restarted against the checkout in the sandbox",
        Some(format!(
            "repobox stack restart {target} --runtime daytona",
            target = target.as_str()
        )),
        Some("restart the same service again after another round of edits".to_owned()),
    )
}

/// Put the supervisor's last words into the refusal that reports its death.
///
/// Only for `hosted_supervisor_exited`, and only ever additive. The exit code
/// says a boot failed; the tail says which phase — `clone_restored`, the RLS
/// parity gate, `uv sync`, `bun run build` — and without it every one of those
/// failures reads the same. A tail that cannot be read is left out silently:
/// the death is the diagnosis, and replacing it with a complaint about a log
/// would bury it.
async fn explain_daytona_boot_failure(
    runtime: &DaytonaRuntime,
    record: &HostedRecord,
    error: RepoboxError,
) -> RepoboxError {
    const TAIL_LINES: usize = 40;
    if error.code != StackErrorCode::HostedSupervisorExited.code() {
        return error;
    }
    let collected = std::sync::Mutex::new(Vec::<String>::new());
    let outcome = runtime
        .stream_hosted_logs(
            record,
            "supervisor",
            TAIL_LINES,
            false,
            Box::pin(std::future::pending()),
            &mut |stream: &str, line: &str| {
                if let Ok(mut lines) = collected.lock() {
                    lines.push(if stream == "stderr" {
                        format!("[stderr] {line}")
                    } else {
                        line.to_owned()
                    });
                }
                Ok(())
            },
        )
        .await;
    let lines = collected.into_inner().unwrap_or_default();
    if outcome.is_err() || lines.is_empty() {
        return error;
    }
    // Already redacted: `stream_hosted_logs` runs the provider's redactor over
    // every line before it reaches this sink.
    StackErrorCode::HostedSupervisorExited.error(format!(
        "{}. The last {} line(s) of its log:\n{}",
        error.message,
        lines.len(),
        lines.join("\n")
    ))
}

/// Start the desktop and sign a URL for the port it is really listening on.
///
/// The port is probed rather than assumed, because the measured answer is not
/// the documented one: `x11vnc` runs with `-rfbport 5901` and 5900 exists only
/// as an IPv6 bind, and signing a URL for a port nothing is listening on
/// produces a link that fails in a browser with no diagnosis.
async fn hosted_daytona_desktop(
    output: &Output,
    runtime: &DaytonaRuntime,
    record: &HostedRecord,
) -> Result<Option<repobox_runtime_daytona::Desktop>> {
    let desktop = runtime.desktop(record, DesktopAction::Start).await?;
    let port = desktop.require_novnc_port(&record.sandbox_name)?;
    output.stream(
        "hosted_desktop",
        &serde_json::json!({
            "status": desktop.status,
            "novnc_port": port,
            "novnc_port_source": desktop.novnc_port_source.map(DesktopPortSource::as_str),
            "vnc_port": desktop.vnc_port,
            "display": desktop.display,
        }),
    )?;
    Ok(Some(desktop))
}

/// Everything a caller needs to use the stack that just came up.
///
/// The signed URLs are in here and they are credentials for their TTL, which
/// is why the expiry is on the envelope beside them rather than left to be
/// discovered: a link that has quietly expired reads as a broken sandbox.
fn hosted_daytona_ready_event(
    record: &HostedRecord,
    previews: &repobox_runtime_daytona::PreviewSet,
    desktop: Option<&repobox_runtime_daytona::Desktop>,
) -> serde_json::Value {
    serde_json::json!({
        "sandbox_id": record.sandbox_id,
        "public": previews.public,
        "token_scope": previews.token_scope(),
        "expires_at": previews.expires_at(),
        "expires_in_seconds": previews.expires_in_seconds,
        "previews": previews
            .previews
            .iter()
            .map(|preview| serde_json::json!({
                "port": preview.port,
                "host": preview.host,
                "entry_url": preview.usable(previews.public),
            }))
            .collect::<Vec<_>>(),
        "desktop": desktop.map(|desktop| serde_json::json!({
            "novnc_port": desktop.novnc_port,
            "url": "repobox stack url --desktop",
        })),
        // Spelled exactly as the parser accepts them. Only `stack sync` takes
        // `--runtime`; every other read verb dispatches on the launch record,
        // and a suggestion carrying a flag that does not parse is worse than
        // no suggestion — an agent runs it, gets `cli_usage_error`, and has to
        // rediscover the grammar this envelope existed to hand it.
        "next": [
            "repobox stack url",
            "repobox stack url --desktop",
            "repobox stack sync --runtime daytona",
            "repobox stack logs supervisor --follow",
            "repobox stack exec -- <argv>",
            "repobox stack down",
        ],
    })
}

/// Refuse `--public` when this environment already holds a private sandbox.
///
/// The flag is create-time and the SDK has no `set_public`, so the only two
/// honest answers are "this launch creates a public sandbox" and "this flag
/// cannot be applied to the sandbox you have". Ignoring it silently is the
/// third, and it is the one that hands an operator a private URL while their
/// own command line says public.
///
/// A record that is *already* public is not refused: the flag and the sandbox
/// agree, and a resume is exactly what the operator wants. A listing that
/// could not be read falls through to the create — a failure to look is not
/// evidence, and refusing on one would block a legitimate first launch.
///
/// It asks `resumable_launch_record`, which is the launch's own question, and
/// deliberately not `latest_record`. The two differ on exactly the case this
/// refusal's own suggestion creates: `stack down --delete` sets
/// `delete_requested` and keeps the record until a later pass observes the
/// sandbox gone, so that record stays the *latest* one while no longer being
/// resumable. Guarding on the latest would refuse `stack up --public`
/// immediately after telling the operator to delete and relaunch with it —
/// a remedy that fails when followed.
///
/// **This is a fast path and not the authority.** It reads outside the
/// checkout lock, so between its answer and the launch's another launch can
/// record a resumable sandbox, and a read that merely failed is
/// indistinguishable here from an absence. `launch_or_resume_locked` repeats
/// the decision under the lock, on the record it is actually about to resume,
/// and that one is what decides. This exists only so the common case is
/// refused before a preflight has been spent, and it shares the refusal's one
/// constructor so the two cannot drift apart.
fn refuse_public_over_existing_private_sandbox(
    runtime: &DaytonaRuntime,
    requested: bool,
) -> Result<()> {
    if !requested {
        return Ok(());
    }
    let Ok(Some(record)) = runtime.resumable_launch_record() else {
        return Ok(());
    };
    if record.public {
        return Ok(());
    }
    Err(repobox_runtime_daytona::public_over_private_sandbox(
        &record,
    ))
}

/// The six `REPOBOX_R2_*` keys a `--data clone` launch needs, resolved.
///
/// This is the wiring the live run found missing. `docs/r2-convention.md` and
/// `dump.rs` both say the keys live at Infisical `<env>:/repobox` — the same
/// tooling bundle `XATA_ORG_API_KEY` is read from — but nothing resolved them,
/// and the sidecar read `os.environ` alone. So a host with Infisical logged in
/// and all six keys correctly published was refused, by an error whose
/// suggestion asked for exactly what was already true. The only way it worked
/// was wrapping the whole launch in `infisical run --path=/repobox`, which
/// happens to put the bundle where the sidecar was looking.
///
/// **A value already in repobox's own environment wins.** That keeps every
/// `infisical run` wrapper, every CI export and every operator override
/// working unchanged, and it means the vault is not consulted at all when the
/// environment already answers — which is also the cheaper path, since an
/// Infisical read is a process spawn.
///
/// The vault is read only for the names the environment did not supply, and a
/// failed read is not fatal on its own: what matters is whether the six names
/// ended up resolvable, and `r2_keys_unavailable` says which ones did not and
/// what the vault read did. A manifest that does not use Infisical simply has
/// no vault half.
async fn hosted_daytona_r2_keys(
    context: &WorkspaceContext,
    cancellation: &OperationCancellation,
) -> Result<(BTreeMap<String, String>, String)> {
    let mut resolved = BTreeMap::new();
    for name in repobox_runtime_daytona::R2_ENV_NAMES {
        if let Ok(value) = env::var(name)
            && !value.trim().is_empty()
        {
            resolved.insert(name.to_owned(), value);
        }
    }
    if resolved.len() == repobox_runtime_daytona::R2_ENV_NAMES.len() {
        return Ok((
            resolved,
            "every name was already in repobox's own environment, so the vault was not read"
                .to_owned(),
        ));
    }
    if context.config.secrets.source != SecretSource::Infisical {
        return Ok((
            resolved,
            format!(
                "this workspace's secret source is `{source:?}`, so there is no Infisical `/repobox` bundle to read",
                source = context.config.secrets.source,
            ),
        ));
    }
    match materialize_bundle_cancellable(
        &InfisicalSource,
        &context.config.data.base_environment,
        crate::secrets::TOOLING_BUNDLE_PATH,
        cancellation,
    )
    .await
    {
        Ok((bundle, _)) => {
            for name in repobox_runtime_daytona::R2_ENV_NAMES {
                if resolved.contains_key(name) {
                    continue;
                }
                if let Some(value) = bundle.get(name)
                    && !value.trim().is_empty()
                {
                    resolved.insert(name.to_owned(), value.clone());
                }
            }
            Ok((
                resolved,
                "the Infisical `/repobox` bundle was read and did not carry them".to_owned(),
            ))
        }
        // A cancellation is the operator's answer, not a fact about this
        // repo's configuration. Absorbing it here would leave the six names
        // unresolved and surface Ctrl-C as `hosted_data_dump_unsupported` —
        // telling a human, and any automation reading the code, that their R2
        // credentials are missing when all that happened is that they stopped
        // the command.
        Err(error) if crate::environment::interruption_error(&error) => Err(error),
        // Every other failure is bounded and already redacted by the bundle
        // layer. Reported rather than raised, because the question is whether
        // the six names are resolvable and a vault that could not be read is
        // only one reason they might not be.
        Err(error) => Ok((
            resolved,
            format!(
                "the Infisical `/repobox` bundle could not be read ({code})",
                code = error.code
            ),
        )),
    }
}

/// The roots a `stack sync` re-stages: the launch's own, when it recorded them.
///
/// A re-resolve from scratch is the wrong default here even though it is the
/// right one for a launch. `--harness-root` has no environment fallback and no
/// sibling search on purpose — absent means "install the pinned tag", a
/// different stack rather than a defaulted one — so a sync that re-resolved
/// would silently drop the harness the sandbox is running its SDK from, and
/// the next boot would install the tag over the worktree with nothing said.
///
/// The record's roots are trusted only as far as they still exist:
/// [`HostedRoots::validate`] runs on the result either way, so a worktree that
/// has since been removed is a named refusal rather than an empty tree.
fn hosted_sync_roots(context: &WorkspaceContext, record: &HostedRecord) -> HostedRoots {
    let mut roots = hosted_roots(context, None);
    if let Some(frontend) = &record.frontend_root {
        roots.frontend.clone_from(frontend);
        roots.frontend_source = repobox_runtime_hosted::roots::FrontendRootSource::Record;
    }
    if record.harness_root.is_some() {
        roots.harness.clone_from(&record.harness_root);
    }
    roots
}

/// The sandbox id a write verb needs, or the refusal that names why there is
/// none.
fn daytona_sandbox_id(record: &HostedRecord) -> Result<String> {
    record
        .sandbox_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            StackErrorCode::HostedSandboxAbsent.error(format!(
                "the launch record for `{}` names no sandbox id",
                record.sandbox_name
            ))
        })
}

/// The hosting-neutral variables this launch owes the supervisor.
///
/// `SANDBOX_PUBLIC_URL` is the **standard** hostname and never the signed one,
/// and that is a decision rather than a convenience. Measured 2026-09-20: a
/// signed preview URL sets no cookie at all and does not authorize the standard
/// host, and its hostname label is a fresh random value on every mint. Baking
/// it into the sandbox's environment would put an expiring, unregisterable
/// origin into every absolute link the app emits, every `MinIO` signature and
/// every identity-provider redirect. The standard hostname is stable across
/// stop/start because the sandbox id is, which is what an origin has to be.
///
/// `SANDBOX_GIT_SHA` comes from the frontend worktree's real `HEAD`, not from
/// the snapshot commit the sync mints: the stamp is build provenance, and a
/// stamp naming a commit that exists in no repository is worse than none.
fn daytona_boot_contract(
    options: &DaytonaLaunchOptions,
    previews: &repobox_runtime_daytona::PreviewSet,
    created: bool,
) -> Result<HostedBootContract> {
    let origin = |port: u16, role: &str| {
        previews
            .get(port)
            .map(|preview| preview.host.clone())
            .ok_or_else(|| {
                StackErrorCode::HostedPreviewUnavailable.error(format!(
                    "no preview hostname was published for port {port}, which is the {role} origin the supervisor bakes into every absolute URL it serves; booting without it would produce a stack whose links point nowhere"
                ))
            })
    };
    let git_sha = repobox_runtime_hosted::bundle::worktree_head(&options.roots.frontend).map_err(
        |error| {
            StackErrorCode::HostedBundleFailed.error(format!(
                "could not read the frontend worktree's HEAD for the release stamp: {error}"
            ))
        },
    )?;
    Ok(HostedBootContract {
        provider: repobox_runtime_daytona::PROVIDER.to_owned(),
        public_url: origin(8080, "gateway")?,
        minio_public_url: origin(9000, "MinIO presign")?,
        git_sha,
        // `1` on every boot over a filesystem a previous boot left behind, `0`
        // only on a sandbox this launch created. It is not an optimization
        // either way: in `preprod-clone` the supervisor re-runs its restore on
        // every boot, and its `CREATE ROLE pepper_app` heredoc runs under
        // `ON_ERROR_STOP=1`, so a warm boot without the teardown dies on
        // `role already exists` before it reaches the RLS gate.
        reset: !created,
        scenario_pack: options.scenario.clone(),
        harness_sdk_path: options
            .roots
            .harness
            .as_ref()
            .map(|_| repobox_runtime_daytona::boot::HARNESS_SDK_PATH.to_owned()),
    })
}

/// What the launch is about to boot, before it boots it.
///
/// Every field is a decision an agent would otherwise have to infer from a
/// 502. `browser_posture` is the one that is not obvious and is the reason it
/// is on the event: a private sandbox's standard hostname answers 401 to a
/// scripted request and redirects a browser to Daytona's own login, so the
/// signed URL is the entry link — and a full browser sign-in flow, which needs
/// a redirect URI an identity provider has registered, needs `--public`.
///
/// Names only, never values: this object is printed and read back.
fn hosted_boot_plan_event(
    options: &DaytonaLaunchOptions,
    boot: &HostedBootContract,
    previews: &repobox_runtime_daytona::PreviewSet,
    start_contract: u32,
    sandbox_env: &BTreeMap<String, String>,
) -> serde_json::Value {
    serde_json::json!({
        "data": options.data.as_str(),
        "start_contract": start_contract,
        "checkout_root": options.roots.checkout,
        "frontend_root": options.roots.frontend,
        "harness_root": options.roots.harness,
        "harness_sdk_path": boot.harness_sdk_path,
        "public_url": boot.public_url,
        "minio_public_url": boot.minio_public_url,
        "git_sha": boot.git_sha,
        "reset": boot.reset,
        "pg_major": repobox_runtime_hosted::supervisor::HOSTED_PG_MAJOR,
        "dev_allowed_origins": boot.dev_allowed_origins(),
        "browser_posture": if previews.public {
            "public_bare"
        } else {
            "private_signed_entry"
        },
        "token_scope": previews.token_scope(),
        "injected_names": sandbox_env.keys().collect::<Vec<_>>(),
        "injected_count": sandbox_env.len(),
    })
}

/// `--detach` is not a parameter here: a Modal sandbox is detached by
/// construction (ADR 0001 §11), so the flag has nothing to change and must not
/// become a readiness opt-out.
async fn launch_hosted_modal_stub(
    output: &Output,
    context: &WorkspaceContext,
    table: &BindingTable,
    roots: &HostedRoots,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let contract = hosted_supervisor_contract(table);
    // Constructed concretely, and only here: launch is the one verb the
    // selection trait deliberately does not carry (§2.2), because Modal bakes
    // an image where another provider syncs a worktree.
    let runtime = ModalRuntime::for_workspace(
        context.workspace_root.clone(),
        context.config.workspace.id,
        &table.environment,
        context.paths.clone(),
        roots.frontend.clone(),
    )
    .with_bake(roots.frontend.clone(), &contract.db_mode);
    // Every cheap, named refusal — the certified entrypoint and the `.npmrc`
    // walks over both trees — runs before a single declared path is read out
    // of the secret store. The returned token is what the launch consumes, so
    // this ordering cannot drift back.
    let preflight = runtime.preflight()?;
    let bundle = hosted_secret_bundle(context, cancellation).await?;
    let control = supervisor_control_env(&contract);
    let sandbox_env = compose_sandbox_env(&bundle.variables, &control)?;
    let mut launch = runtime
        .launch_stub_with_secrets(preflight, Some(&sandbox_env))
        .await?;
    let injected_names = sandbox_env.keys().cloned().collect::<Vec<_>>();
    let control_names = control.keys().cloned().collect::<Vec<_>>();
    let allowlisted_names = injected_names
        .iter()
        .filter(|name| !is_supervisor_control(name))
        .cloned()
        .collect::<Vec<_>>();
    // The launch record now holds the sandbox identity and both tunnels, so
    // every envelope from here on carries the gateway instead of loopback.
    let mut table = table.clone();
    table.hosted_runtime_observed = Some(hosted_runtime_info_from_record(
        &launch.record,
        HostedReadiness::NotChecked,
    ));
    apply_hosted_gateway_urls(
        &mut table,
        launch.record.gateway_url(),
        launch.record.minio_url(),
    );
    let table = table;
    // Computed once and carried by both the streamed plan and the closing
    // mutation envelope: the boot-fatal compositions are still true after the
    // readiness gate has run, and an agent that only reads the final envelope
    // must not see them silently dropped.
    let seed_role = seed_role_for_checkout(&context.workspace_root);
    let mut hosted_warnings = hosted_supervisor_warnings(&contract, seed_role);
    hosted_warnings.extend(hosted_divergence_warning(
        &bundle.divergence_routed_names,
        &context.config.secrets.bundle_divergence,
    ));
    let mut plan = stack_plan(
        context,
        &table,
        "up",
        hosted_secret_assignments(&injected_names, &bundle.provenance),
        None,
    );
    plan.warnings.extend(hosted_warnings.iter().cloned());
    output.stream("plan", &plan)?;
    output.stream(
        "hosted_secret_plan",
        &serde_json::json!({
            "allowlisted_names": allowlisted_names,
            "count": allowlisted_names.len(),
            "injected_names": injected_names,
            "injected_count": injected_names.len(),
            "control_names": control_names,
            "sources": bundle.sources,
            "bundle_divergence_frontend_names": bundle.divergence_routed_names,
        }),
    )?;
    output.stream(
        "hosted_supervisor_contract",
        &hosted_supervisor_contract_event(&contract, seed_role, &control_names, true),
    )?;
    output.stream(
        "hosted_checkout_lock",
        &serde_json::json!({
            "held": runtime.checkout_lock_held(),
        }),
    )?;
    output.stream(
        "hosted_record_written",
        &serde_json::json!({
            "path_basename": launch.record_path.file_name().and_then(|name| name.to_str()),
            "launch_id": launch.launch_id,
            "mode": "0600",
        }),
    )?;
    output.stream(
        "hosted_runtime",
        &serde_json::json!({
            "provider": "modal",
            "sandbox_id": launch.record.sandbox_id,
            "sandbox_name": launch.record.sandbox_name,
            "workspace_id": launch.record.workspace_id,
            "host_id": launch.record.host_id,
        }),
    )?;
    output.stream(
        "hosted_image",
        &serde_json::json!({
            "cache_hit": launch.cache_hit,
            "db_mode": launch.db_mode,
            "stack": launch.stack,
        }),
    )?;
    for (port, role) in [(8080_u16, "gateway"), (9000, "minio_presign")] {
        if let Some(url) = launch.record.tunnels.get(&port.to_string()) {
            output.stream(
                "hosted_tunnel",
                &serde_json::json!({
                    "port": port,
                    "role": role,
                    "url": url,
                }),
            )?;
        }
    }
    let readiness = gate_hosted_readiness(output, &runtime, &mut launch, cancellation).await?;
    let mut result = table;
    result.hosted_runtime_observed =
        Some(hosted_runtime_info_from_record(&launch.record, readiness));
    let mut result = stack_plan(
        context,
        &result,
        "up",
        hosted_secret_assignments(&injected_names, &bundle.provenance),
        None,
    );
    result.warnings.extend(hosted_warnings);
    output.stream_mutation(
        &result,
        Some("repobox stack down".to_owned()),
        Some("terminate the hosted Modal sandbox".to_owned()),
    )
}

/// Prove the sandbox is serving before `stack up` may report success.
///
/// `Sandbox.create` returns once the tunnels are allocated, which is why the
/// audit's live launch exited 0 in 29s for a sandbox whose entrypoint had
/// already died. Readiness is only ever observed from the host (a sandbox
/// cannot reliably reach its own public tunnel, platform#725): `000` and `502`
/// are not-ready, only `200` is ready, and an exhausted budget is
/// `hosted_not_ready_timeout` with the record left on disk so `stack down`
/// can still clean up.
///
/// `--detach` does **not** opt out. ADR 0001 §11 makes the flag a no-op for a
/// hosted stack ("`start()` always results in a detached Modal sandbox …
/// `--detach` does not change the sandbox"), and the audit's live P0 repro
/// passed `--detach` — so honouring it here would hand every CI invocation the
/// exit-0-for-a-dead-sandbox bug back. The only opt-out is
/// `REPOBOX_HOSTED_SKIP_READY=1`, which reports `not_checked`, never `ready`.
///
/// The gate also interleaves control-plane **liveness** polls, because the
/// audit's P0 was not only an exit-0: the Wave-1 gate that replaced it then
/// probed a corpse's gateway for four minutes and timed out claiming "the
/// sandbox is still running". An exited sandbox now ends the gate at the first
/// liveness poll with `hosted_sandbox_exited`.
async fn gate_hosted_readiness(
    output: &Output,
    runtime: &ModalRuntime,
    launch: &mut repobox_runtime_modal::HostedLaunch,
    cancellation: &OperationCancellation,
) -> Result<HostedReadiness> {
    if repobox_runtime_modal::gate_skipped_by_environment() {
        return Ok(HostedReadiness::NotChecked);
    }
    let Some(gateway) = launch.record.gateway_url().map(str::to_owned) else {
        return Ok(HostedReadiness::Unknown);
    };
    let budget = ReadyBudget::from_environment();
    let probe = ReadinessProbe::for_provider(budget.request_timeout, RuntimeSelector::Modal)?;
    // A snapshot, because `mark_hosted_record_ready` below takes `&mut
    // launch.record`. Only `sandbox_id` decides a poll, and that is fixed for
    // the life of the launch.
    let gated_record = launch.record.clone();
    // Reporting every observation matters as much as the verdict: without it an
    // agent watching a long `hosted_not_ready` run cannot tell "still booting"
    // from "nobody ever asked", which is the confusion the old timeout message
    // created by asserting liveness the gate had never checked. A failed emit
    // must not read as a dead sandbox, so the write is not allowed to fail the
    // poll; every other write on this path is checked and surfaces the same
    // broken stdout.
    let report = |liveness: &Liveness| {
        let _ = output.stream(
            "hosted_liveness",
            &hosted_liveness_event(&gated_record, liveness),
        );
    };
    let liveness =
        repobox_runtime_modal::RecordedSandboxLiveness::new(runtime, &gated_record, &report);
    let mut legs = vec![(ReadyLeg::Gateway, gateway)];
    if let Some(minio) = launch.record.minio_url().map(str::to_owned) {
        legs.push((ReadyLeg::Minio, minio));
    }
    // One budget covers the whole gate: two legs must not be able to spend two
    // full cold-boot budgets back to back.
    let started = std::time::Instant::now();
    for (leg, origin) in legs {
        let budget = budget.remaining_after(started.elapsed());
        let waited = wait_until_ready(
            &probe,
            leg,
            &origin,
            budget,
            Some(&liveness),
            |attempt, class| {
                cancellation.check()?;
                output.stream(
                    "hosted_not_ready",
                    &serde_json::json!({
                        "path": leg.path(),
                        "http_class": class,
                        "attempt": attempt,
                    }),
                )
            },
        )
        .await;
        let attempts = match waited {
            Ok(attempts) => attempts,
            Err(error) => {
                return Err(free_checkout_after_proven_exit(
                    output,
                    runtime,
                    &gated_record,
                    error,
                ));
            }
        };
        output.stream(
            "hosted_ready",
            &serde_json::json!({
                "path": leg.path(),
                "http_class": "200",
                "attempt": attempts,
            }),
        )?;
        // Remember that this launch served at least once, so a later non-200
        // on `stack status` reads as unhealthy rather than still-starting.
        // Stamped as soon as the gateway serves: a launch whose MinIO leg then
        // times out has still been observed serving, and reporting `starting`
        // for it would understate a stack that regressed.
        if leg == ReadyLeg::Gateway {
            mark_hosted_record_ready(&launch.record_path, &mut launch.record)?;
        }
    }
    Ok(HostedReadiness::Ready)
}

/// Hand the checkout back as soon as the control plane proves this launch's
/// sandbox is dead, and say so on the stream.
///
/// The gate runs *after* `launch_stub_with_secrets` has retained the checkout
/// lock, which is outside the lock's RAII scope — so a launch that created a
/// sandbox and then watched it exit used to keep the lock for a sandbox that
/// could never serve. platform#250 recorded what that costs: every later
/// `stack up` on the worktree was refused with `hosted_checkout_lock_held`
/// whose suggestion is a `stack down`, and the run's only `hosted_checkout_lock`
/// event for the whole launch said `{"held": true}` — the `{held, release}`
/// pair the agent contract promises was never emitted at all.
///
/// Only a **proven** exit frees the lock. `hosted_not_ready_timeout` leaves it
/// exactly where it is: that launch may still own a live, billed sandbox, and
/// releasing on a timeout would let a second `stack up` bill a second one.
///
/// The record is deliberately kept, so the `stack logs` / `stack status` /
/// `stack down` the error suggests still resolve to this sandbox.
///
/// The exit stays the diagnosis whatever the release does: a lock that could
/// not be let go is reported on the event and in the message, never by
/// replacing the error that explains why the launch failed. The message only
/// claims the checkout is free once the release actually said so — the whole
/// complaint in platform#250 is an error that promised something no later
/// command could deliver, and a hedged sentence here would repeat it.
fn free_checkout_after_proven_exit(
    output: &Output,
    runtime: &ModalRuntime,
    record: &HostedRecord,
    error: RepoboxError,
) -> RepoboxError {
    if error.code != StackErrorCode::HostedSandboxExited.code() {
        return error;
    }
    let release = runtime.release_checkout_lock_for_exited_sandbox(record);
    // Read `held` back off the filesystem rather than inferring it from the
    // release, exactly as `stack down` does: `held` is the state an agent acts
    // on next, and a superseded lock is still held by someone.
    let held = runtime.checkout_lock_held();
    let _ = output.stream(
        "hosted_checkout_lock",
        &serde_json::json!({ "held": held, "release": release }),
    );
    StackErrorCode::HostedSandboxExited.error(format!(
        "{}{}",
        error.message,
        checkout_release_clause(held, &release, runtime.environment())
    ))
}

/// What the launch should say about the checkout it was holding.
///
/// The recovery this names has to be safe as well as executable, and those
/// pull apart on the `superseded` path: a `repobox stack down --force` walks
/// **every** record in the environment, so recommending it when a replacement
/// launch owns the lock would terminate that launch's live sandbox and delete
/// its record. So `--force` is named only when the removal errored on a lock
/// this launch had already resolved as its own (`failed:<code>`). Any other
/// held lock is one this launch cannot prove it owns, and the safe advice is
/// to leave it alone and let `stack prune` reap this launch's own record by
/// its TTL.
fn checkout_release_clause(held: bool, release: &str, environment: &str) -> String {
    if !held {
        return ", and this checkout's lock was released, so a replacement `repobox stack up` is not refused"
            .to_owned();
    }
    if let Some(code) = release.strip_prefix("failed:") {
        return format!(
            ", but releasing this checkout's lock failed ({code}), so run `repobox stack down --environment {environment} --force` before relaunching"
        );
    }
    format!(
        ", and this checkout's lock is now held by a launch this one cannot prove is itself ({release}), so it was left alone; do not clear it with `repobox stack down --force`, which would terminate that launch's sandbox — this launch's own record is reaped by `repobox stack prune`"
    )
}

/// The secret-free `hosted_liveness` payload, also used as the additive
/// `liveness` object on `stack status`.
fn hosted_liveness_event(record: &HostedRecord, liveness: &Liveness) -> serde_json::Value {
    serde_json::json!({
        "sandbox_id": record.sandbox_id,
        "state": liveness.state(),
        "exit_code": liveness.exit_code(),
    })
}

/// The newest hosted launch record for this workspace and environment that
/// proves a sandbox was actually created.
///
/// This is the seam the audit found broken: Phase C writes hosted records,
/// Phase A's read surfaces only ever opened `stack/state.json`, so a live,
/// billed sandbox was invisible to `status`, `url`, `list`, `logs`, and
/// `restart` — each answering `stack_not_running` with a suggestion that
/// loops an agent into `hosted_checkout_lock_held`.
///
/// The discriminator is `sandbox_id`, the same proof
/// `terminate_response_proves_identity` demands before deleting a record. A
/// reservation-only record — written before `create`, stranded when `create`
/// fails — proves no sandbox, so answering `running: true` from it would be
/// the same class of lie as the launch that exited 0 for a dead sandbox, and
/// it would shadow a live *local* stack in this workspace forever. Those
/// records fall through to the local path. Teardown is unaffected:
/// `terminate_stub` walks every record on disk, proven or not.
pub(crate) fn hosted_record_for(
    context: &WorkspaceContext,
    environment: &str,
) -> Result<Option<HostedRecord>> {
    Ok(hosted_records_for(context, environment)?
        .into_iter()
        .find(hosted_record_proves_a_sandbox))
}

/// Whether a hosted record is evidence of a sandbox that was really created.
///
/// Expiry is deliberately *not* part of this test: nothing reaps hosted
/// sandboxes yet, so an expired record can still describe a live, billed
/// sandbox. Dropping it would hide that sandbox from every read surface while
/// its checkout lock stayed held. `stack status` reports what a probe proves
/// instead.
fn hosted_record_proves_a_sandbox(record: &HostedRecord) -> bool {
    record
        .sandbox_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
}

/// `stack url` for a workspace whose stack lives in a Daytona sandbox.
///
/// Every URL here is minted on the spot and none of it is persisted. That is
/// the whole shape of the decision: the durable half of a Daytona preview — the
/// hostname `{port}-{sandboxId}.<proxy-domain>` — is derivable and carries no
/// credential, and the half that opens a private sandbox is a signed,
/// port-scoped, expiring token that would be a stale credential on disk by the
/// next resume.
///
/// The envelope is additive over the `{environment, urls}` every `stack url`
/// answers with: `previews`, `expires_at`, `expires_in_seconds`, `token_scope`,
/// `public`, and — under `--header` — `header`.
async fn hosted_daytona_url(
    output: &Output,
    context: &WorkspaceContext,
    environment: &str,
    record: &HostedRecord,
    args: &crate::cli::StackUrlArgs,
) -> Result<()> {
    let runtime = daytona_runtime(context, environment);
    // `--desktop` narrows the whole answer to one port, and that port is
    // **probed** rather than named: it starts the desktop if it is not up,
    // reads the port websockify is really listening on, and signs only that. A
    // port nobody is listening on is refused before anything is signed, because
    // a signed URL for a dead port fails in a browser with no diagnosis at all.
    let desktop = if args.desktop {
        let desktop = runtime.desktop(record, DesktopAction::Start).await?;
        desktop.require_novnc_port(&record.sandbox_name)?;
        Some(desktop)
    } else {
        None
    };
    let novnc_port = desktop.as_ref().and_then(|desktop| desktop.novnc_port);
    let ports = match novnc_port {
        Some(port) => vec![port],
        None => daytona_preview_ports(record),
    };
    let previews = runtime.preview_urls(record, &ports, args.expires).await?;
    let urls = match novnc_port {
        Some(port) => daytona_desktop_url_map(&previews, port),
        None => daytona_url_map(&previews),
    };
    if let Some(binding) = args.binding.as_deref()
        && !urls.contains_key(binding)
    {
        return Err(StackErrorCode::UnknownBinding.error(format!(
            "binding `{binding}` has no hosted URL; this Daytona stack publishes {}",
            urls.keys().cloned().collect::<Vec<_>>().join(", ")
        )));
    }
    let filtered = urls
        .iter()
        .filter(|(name, _)| {
            args.binding
                .as_deref()
                .is_none_or(|binding| binding == name.as_str())
        })
        .map(|(name, url)| (name.clone(), url.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut envelope = serde_json::json!({
        "environment": environment,
        "urls": filtered,
        // `previews` is the whole truth and `urls` is the convenience view of
        // it: the stable host sits beside the signed URL so a consumer that
        // needs a build-time constant (a WorkOS redirect, MinIO's presign
        // endpoint) takes the one that does not expire, and a consumer that
        // needs to open a link takes the one that does.
        "previews": previews
            .previews
            .iter()
            .map(|preview| serde_json::json!({
                "port": preview.port,
                "host": preview.host,
                "signed_url": preview.signed_url,
                "expires_at": preview.expires_at,
            }))
            .collect::<Vec<_>>(),
        "expires_at": previews.expires_at(),
        "expires_in_seconds": previews.expires_in_seconds,
        "token_scope": previews.token_scope(),
        "public": previews.public,
        "runtime": hosted_runtime_info_from_record(record, HostedReadiness::NotChecked),
    });
    if let Some(desktop) = desktop.as_ref() {
        envelope["desktop"] = serde_json::json!({
            "status": desktop.status,
            "novnc_port": desktop.novnc_port,
            // Reported beside the port and never folded into it: a probed value
            // and a documented default are not the same claim, and a reader who
            // cannot tell them apart will eventually open a URL for a port
            // nothing is listening on.
            "desktop_port_source": desktop.novnc_port_source.map(DesktopPortSource::as_str),
            "vnc_port": desktop.vnc_port,
            "display": desktop.display,
            "listening_ports": desktop.listening_ports,
        });
    }
    if args.header {
        let (name, value) = repobox_runtime_daytona::preview::skip_warning_header();
        envelope["header"] = serde_json::json!({
            name: value,
            "curl": repobox_runtime_daytona::preview::skip_warning_curl(),
        });
    }
    output.data("stack url", &envelope)
}

/// The ports a `stack url` signs: the ones the launch published.
///
/// Read off the record rather than from today's constant, because a record
/// written by a build that published a different port set describes a sandbox
/// that really has those ports — and signing a port nothing is listening on is
/// the failure PR9's rule exists to prevent. The constant is the fallback for
/// records written before `ports` shipped.
fn daytona_preview_ports(record: &HostedRecord) -> Vec<u16> {
    if record.ports.is_empty() {
        return repobox_runtime_daytona::lifecycle::STANDARD_PORTS.to_vec();
    }
    record.ports.clone()
}

/// The binding names a signed preview set answers to.
///
/// `web`/`api`/`health` come off `:8080`, which is nginx, and `minio` off
/// `:9000`. A port with no name of its own is published as `port-<n>` rather
/// than dropped: a launch that opened a port an agent asked for must be able to
/// give back the URL for it.
fn daytona_url_map(previews: &repobox_runtime_daytona::PreviewSet) -> BTreeMap<String, String> {
    let mut urls = BTreeMap::new();
    for preview in &previews.previews {
        let base = preview
            .usable(previews.public)
            .trim_end_matches('/')
            .to_owned();
        match preview.port {
            8080 => {
                urls.insert("web".to_owned(), format!("{base}/"));
                urls.insert("api".to_owned(), format!("{base}/api-backend/"));
                urls.insert("health".to_owned(), format!("{base}{GATEWAY_HEALTH_PATH}"));
            }
            9000 => {
                urls.insert("minio".to_owned(), format!("{base}/"));
            }
            other => {
                urls.insert(format!("port-{other}"), format!("{base}/"));
            }
        }
    }
    urls
}

/// The one binding `--desktop` publishes, with the entry path noVNC needs.
///
/// `/vnc.html` rather than `/`: measured, the preview root serves websockify's
/// own directory listing of the noVNC install tree, which is useless to an
/// operator and a small information leak besides.
fn daytona_desktop_url_map(
    previews: &repobox_runtime_daytona::PreviewSet,
    novnc_port: u16,
) -> BTreeMap<String, String> {
    let mut urls = BTreeMap::new();
    if let Some(preview) = previews.get(novnc_port) {
        urls.insert(
            "desktop".to_owned(),
            repobox_runtime_daytona::desktop::novnc_url(preview.usable(previews.public)),
        );
    }
    urls
}

/// The URL map ADR 0001 §5 promises for a hosted stack.
fn hosted_url_map(record: &HostedRecord) -> BTreeMap<String, String> {
    let mut urls = BTreeMap::new();
    if let Some(gateway) = record.gateway_url() {
        let gateway = gateway.trim_end_matches('/');
        urls.insert("web".to_owned(), format!("{gateway}/"));
        urls.insert("api".to_owned(), format!("{gateway}/api-backend/"));
        urls.insert(
            "health".to_owned(),
            format!("{gateway}{GATEWAY_HEALTH_PATH}"),
        );
    }
    if let Some(minio) = record.minio_url() {
        urls.insert("minio".to_owned(), minio.to_owned());
    }
    urls
}

// `StackErrorCode::HostedOperationUnsupported` has no constructor here any
// more: `logs` was its last caller and ADR 0001 PR5 implemented it, while
// `exec` and `restart` carry their own codes so their suggestions can name a
// concrete recovery. The catalog entry stays — removing a stable error code is
// a contract break, and it remains the shape a future unshipped hosted verb
// refuses in — but keeping a dead constructor for it would be the "dead code
// standing in for a surface" the audit called out.

/// Resolves when the operator asks a hosted follow to stop.
///
/// `stack logs --follow` is the one stack verb with no natural end, and
/// `stack logs` is not on `main.rs`'s graceful-interruption list, so nothing
/// else in this process turns a Ctrl-C into an exit. Something in the process
/// *does* catch SIGINT — an interrupted follow was observed hanging until
/// SIGKILL — so this listens explicitly rather than relying on the default
/// disposition.
///
/// A bounded tail never waits on this: it has its own deadline, and a future
/// that can never resolve is cheaper than a signal registration.
async fn follow_interrupted(cancellation: &OperationCancellation, follow: bool) {
    if !follow {
        return std::future::pending().await;
    }
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        if let Some(terminate) = terminate.as_mut() {
            tokio::select! {
                () = cancellation.cancelled() => {}
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    tokio::select! {
        () = cancellation.cancelled() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

/// `stack logs` for a workspace whose stack lives in a Modal sandbox.
///
/// The certified supervisor writes every service's output to a file under
/// `/tmp/neura-logs`, so this reads that surface through the sidecar's
/// `logs` verb (`sandbox.exec tail`) rather than the sandbox's entrypoint
/// stdout — see the module docs on `repobox_runtime_modal::logs` for why.
///
/// Every line is redacted inside the runtime crate before it gets here: the
/// supervisor log is the entrypoint's own stdout, which prints composition
/// axes, `psql` invocations and `MinIO` startup banners.
async fn hosted_stack_logs(
    output: &Output,
    context: &WorkspaceContext,
    environment: &str,
    record: &HostedRecord,
    args: &crate::cli::StackLogsArgs,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let source = resolve_hosted_log_source(args.binding.as_deref())?;
    // One event names the mapping, so `hosted_log` can stay the ADR's
    // `{binding, stream, line}` instead of repeating the path on every line.
    output.stream(
        "hosted_log_source",
        &serde_json::json!({
            "binding": args.binding,
            "source": source,
            "path": hosted_log_path(source),
            "tail": args.tail,
            "follow": args.follow,
            "sandbox_id": record.sandbox_id,
        }),
    )?;
    let runtimes = hosted_runtimes(context, environment);
    let outcome = runtimes
        .resolve(&record.provider)?
        .stream_hosted_logs(
            record,
            source,
            args.tail,
            args.follow,
            Box::pin(follow_interrupted(cancellation, args.follow)),
            &mut |stream, line| {
                cancellation.check()?;
                output.stream(
                    "hosted_log",
                    &serde_json::json!({
                        "binding": source,
                        // Additive, and the key an agent can actually join on:
                        // `hosted_log_source.binding` is what was *typed*
                        // (`blob`, or null), while ADR 0001 §10 fixes this
                        // event's `binding` as the resolved source (`minio`).
                        // Two keys that disagree under one name join to
                        // nothing; `source` is identical in both events.
                        "source": source,
                        "stream": stream,
                        "line": line,
                    }),
                )
            },
        )
        .await?;
    // Honest EOF: `exit_code` is the remote `tail`'s, and it is `null` — not
    // `0` — when the stream ended without the sidecar reporting one, because a
    // finish nobody observed is not a clean finish.
    output.stream(
        "hosted_log_eof",
        &serde_json::json!({
            "binding": source,
            "source": source,
            "lines": outcome.lines,
            // A broken remote stream contributes a marker line to the output
            // but not to `lines`: the count is what the log held.
            "stream_errors": outcome.stream_errors,
            "exit_code": outcome.exit_code,
            "reason": outcome.reason(),
        }),
    )?;
    match outcome.failing_exit_code() {
        Some(code) => Err(hosted_log_unavailable(source, code)),
        None => Ok(()),
    }
}

/// Report the database this hosted launch really baked, not the manifest default.
///
/// `--hosted modal` refuses shared Postgres outright
/// (`hosted_shared_postgres_refused`), so a hosted record can never
/// legitimately mean shared: the database is either in the sandbox
/// (`postgres`) or a host Xata branch (`xata`). A status rebuilt from manifest
/// defaults would otherwise name preprod.
///
/// A record with no `db_mode` — every record written before the field shipped —
/// therefore resolves to the in-sandbox server rather than leaving the manifest
/// default in place. Absent evidence must not be able to name production.
fn apply_hosted_postgres_mode(table: &mut BindingTable, db_mode: Option<&str>) {
    let mode = match db_mode {
        Some(SUPERVISOR_DB_XATA) => BindingMode::Branch,
        _ => BindingMode::Local,
    };
    for binding in &mut table.bindings {
        if binding.wire.name == "postgres" && binding.wire.mode != BindingMode::Off {
            binding.wire.mode = mode;
            binding.wire.mode_source = ModeSource::Guard;
        }
    }
}

/// `stack status` for a workspace whose stack lives in a Modal sandbox.
///
/// One host-side probe of `{gateway}/api-health` decides `health_state`:
/// `200` is healthy, `000`/`502` are starting (or unhealthy once this launch
/// has already served a `200`), and no gateway or no probe is `unknown`. Code
/// rows report `pid: null` and `detail: in-sandbox process` because there is
/// no host child to report (ADR 0001 §4).
/// Whether a live local stack shares this environment with a hosted sandbox.
///
/// Only ever true for a state that predates launch-time mutual exclusion, so
/// it is reported rather than repaired: choosing which of the two to tear down
/// is the operator's call, and `stack down` handles both halves.
async fn local_stack_is_also_live(context: &WorkspaceContext, environment: &str) -> Result<bool> {
    let state_path = stack_state_path(context, environment);
    let Some(state) = with_stack_lock(&state_path, || read_stack_state_if_present(&state_path))?
    else {
        return Ok(false);
    };
    local_stack_is_running(context, &state).await
}

async fn hosted_stack_status(
    output: &Output,
    context: &WorkspaceContext,
    environment: &str,
    record: &HostedRecord,
    local_also_live: bool,
) -> Result<()> {
    let readiness = observe_readiness(record.gateway_url(), ReadyLeg::Gateway).await;
    // Liveness only when the HTTP probe did not prove the gateway is serving.
    // A `200` needs no second opinion, and a probe the operator turned off
    // (`readiness: not_checked`) must not be quietly turned back on by spending
    // a control-plane round trip instead.
    let liveness = if matches!(
        readiness,
        HostedReadiness::NotReady | HostedReadiness::Unknown
    ) {
        // Resolved here rather than at the top of the function on purpose: a
        // gateway that answered 200 has already proven the sandbox, and a
        // record naming a provider this build cannot drive should not turn a
        // status that succeeded into a refusal.
        hosted_runtimes(context, environment)
            .resolve(&record.provider)?
            .observe_sandbox_liveness_for_status(record)
            .await
    } else {
        Liveness::NotChecked
    };
    let gateway_health =
        repobox_runtime_modal::binding_health(readiness, record.ready_at.is_some(), &liveness);
    let mut table = resolve_modes_with_hosted_runtime(
        &context.config,
        environment,
        &ModeSelections::default(),
        true,
        Some(RuntimeSelector::Modal),
    )?;
    table.hosted_runtime_observed = Some(hosted_runtime_info_from_record(record, readiness));
    apply_hosted_postgres_mode(&mut table, record.db_mode.as_deref());
    apply_hosted_gateway_urls(&mut table, record.gateway_url(), record.minio_url());
    let observations = table
        .bindings
        .iter()
        .map(|binding| {
            let observation = if binding.wire.mode == BindingMode::Off {
                BindingObservation {
                    health: BindingHealth::NotApplicable,
                    pid: None,
                    detail: None,
                }
            } else {
                BindingObservation {
                    // Only the gateway is observed from the host; the rest of
                    // the supervisor is inside the sandbox and this release
                    // has no in-sandbox probe, so it must not be claimed.
                    health: if binding.wire.kind == BindingKind::Code {
                        gateway_health
                    } else {
                        BindingHealth::Unknown
                    },
                    pid: None,
                    detail: Some("in-sandbox process".to_owned()),
                }
            };
            (binding.wire.name.clone(), observation)
        })
        .collect::<BTreeMap<_, _>>();
    let status = stack_status_from_table(&table, &observations);
    let mut data = serde_json::to_value(status).map_err(|error| {
        invalid_stack_state(format!("could not serialize hosted stack status: {error}"))
    })?;
    data.as_object_mut()
        .expect("StackStatus serializes as an object")
        .insert(
            "instances".to_owned(),
            serde_json::json!([{
                "name": record.sandbox_name,
                "member": null,
                "driver": record.provider,
                "services": [{
                    "name": "sandbox",
                    "state": readiness,
                    "health": null,
                    "instance": record.sandbox_id,
                }],
            }]),
        );
    // Additive, always present on a hosted status: `readiness` is what the
    // gateway answered, `liveness` is whether the sandbox behind it is still
    // running at all. A `not_ready` reading means something entirely different
    // depending on which of the two it is, and the audit's live P0 is exactly
    // the case where they disagreed.
    data.as_object_mut()
        .expect("StackStatus serializes as an object")
        .insert(
            "liveness".to_owned(),
            hosted_liveness_event(record, &liveness),
        );
    if local_also_live {
        // Additive, and only present when the conflict is real. The bindings
        // above describe the sandbox; this says out loud that they are not the
        // whole story for this environment, and that one `stack down` clears
        // whichever half the operator decides to drop.
        data.as_object_mut()
            .expect("StackStatus serializes as an object")
            .insert(
                "conflict".to_owned(),
                serde_json::json!({
                    "code": "hosted_and_local_stack_both_live",
                    "surfaces": ["hosted", "local"],
                    "message": "a hosted Modal sandbox and a live local stack both claim this environment; the bindings reported here describe the sandbox only",
                    "suggestion": "Run `repobox stack down` to clear the hosted sandbox (add `--force` if the teardown cannot prove it is gone), or stop the local stack, so one surface owns this environment.",
                }),
            );
    }
    output.data("stack status", &data)
}

/// `stack exec` for a workspace whose stack lives in a Modal sandbox.
///
/// ADR 0001 §11: the argv goes through the sidecar's `exec` verb —
/// `sandbox.exec(*argv)` then `proc.wait()` — and never through `app.rs`
/// `run_stack_process`. The vector stays a vector the whole way down, so an
/// argument holding `;` or `$(…)` is an argument, not syntax.
///
/// Three deliberate differences from the local path, all of them consequences
/// of the command running somewhere else:
///
/// * **No secret bundle is composed on the host.** The sandbox already holds
///   the environment its launch injected. Materializing the host's bundle here
///   — even only to build a value-based redactor — would re-create the audit's
///   finding, a `stack exec` carrying the full preprod bundle.
/// * **Output is redacted by shape**, inside `repobox-runtime-modal`, before it
///   can reach stdout. That is the redactor available without holding values.
/// * **`reject_shared_migration` is not consulted**, because it cannot fire:
///   `--hosted modal` refuses shared Postgres at parse time, so a hosted
///   record's data plane is in-sandbox or a host Xata branch, never shared.
///
/// Exit-code parity with Wave 1's local fix is the point: a completed remote
/// child emits `result` carrying `exit_code` and this process terminates with
/// that same code.
async fn hosted_stack_exec(
    output: &Output,
    context: &WorkspaceContext,
    environment: &str,
    record: &HostedRecord,
    argv: &[String],
    dry_run: bool,
    cancellation: &OperationCancellation,
) -> Result<()> {
    // `hosted_record_for` only yields proven records, so this is the guarantee
    // restated where it is used rather than assumed across a function boundary.
    let Some(sandbox_id) = record
        .sandbox_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Err(StackErrorCode::StackNotRunning.error(format!(
            "the hosted Modal record for `{environment}` proves no sandbox, so there is nothing to exec in"
        )));
    };
    let runtime_info = hosted_runtime_info_from_record(record, HostedReadiness::NotChecked);
    if dry_run {
        // Nothing is contacted: no sidecar, no Modal, no secret store. ADR 0001
        // A4 refused this preview while hosted exec did not exist; now that it
        // does, the preview describes a command that can actually run.
        return output.stream_mutation(
            &serde_json::json!({
                "command": "stack exec",
                "environment": environment,
                "runtime": runtime_info,
                "argv_head": argv.first(),
                "workdir": repobox_runtime_modal::HOSTED_EXEC_WORKDIR,
                "executed": false,
            }),
            Some("repobox stack down".to_owned()),
            Some("terminate the hosted Modal sandbox this command would run in".to_owned()),
        );
    }
    let runtimes = hosted_runtimes(context, environment);
    let runtime = runtimes.resolve(&record.provider)?;
    // The sink is infallible so a failed write cannot abandon the sidecar — and
    // the remote command behind it — mid-verb. The first error is kept and
    // raised once the stream has drained.
    let mut stream_error: Option<RepoboxError> = None;
    let json = output.json();
    let mut sink = |stream: &str, line: &str| {
        if stream_error.is_some() {
            return;
        }
        if json {
            if let Err(error) = output.stream(
                "log",
                &serde_json::json!({
                    "service": "sandbox",
                    "stream": stream,
                    "line": line,
                }),
            ) {
                stream_error = Some(error);
            }
        } else if stream == "stderr" {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    };
    let running = runtime.exec(record, sandbox_id, argv, &mut sink);
    // Ctrl-C and SIGTERM already reach here: `app::run` cancels this token for
    // every stack verb. Without this select the token was never read, so an
    // interrupt was swallowed and the caller waited out the full command —
    // measured at 59s of a 60s command, then exit 0. Dropping the future
    // signals the sidecar's process group (`SidecarProcessGroup::drop`); the
    // *remote* command keeps running until its own deadline.
    //
    // The message is built here rather than taken from
    // `repobox_process::operation_interrupted`, whose text ends "cleanup
    // completed". On this path nothing was cleaned up remotely and nothing
    // could be: the command is still running inside a sandbox this process no
    // longer waits on. Overriding only the suggestion would leave the message
    // asserting a completion nobody checked, and the two halves of one envelope
    // would tell a reader — or a `--json` consumer — different stories. The
    // code stays `operation_interrupted`: it is a stable code the contract pins,
    // and what happened *is* an interrupt.
    let completed = tokio::select! {
        biased;
        completed = running => completed?,
        () = cancellation.cancelled() => {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "operation_interrupted",
                "`repobox stack exec` was interrupted while its command was still running in the hosted Modal sandbox; the command's exit status is unknown, and it keeps running there until it finishes or its own deadline expires",
            )
            .with_suggestion(
                "The sandbox is still running and still recorded, so do not run `repobox stack down`: the remote command keeps running until its own deadline (`REPOBOX_MODAL_EXEC_TIMEOUT_SECONDS`), and re-running `repobox stack exec` starts a new one.",
            ));
        }
    };
    if let Some(error) = stream_error {
        return Err(error);
    }
    if json {
        // Human mode already printed the command's own stdout and stderr, and
        // the `result` receipt below carries the same `argv_head` and exit
        // code. Emitting this as raw JSON there would corrupt
        // `repobox stack exec -- cat x.json | jq` for no added information.
        output.stream(
            "hosted_exec",
            &serde_json::json!({
                "argv_head": completed.argv_head,
                "returncode": completed.returncode,
            }),
        )?;
    }
    output.stream_mutation(
        &serde_json::json!({
            "command": "stack exec",
            "environment": environment,
            "runtime": runtime_info,
            "argv_head": completed.argv_head,
            "exit_code": completed.returncode,
        }),
        Some("repobox stack down".to_owned()),
        Some("terminate the hosted Modal sandbox the command ran in".to_owned()),
    )?;
    if completed.returncode != 0 {
        std::process::exit(i32::from(completed.returncode));
    }
    Ok(())
}

/// The three host worktrees this invocation stages, resolved once.
///
/// `args` is `None` for every surface that is not a launch: a read verb has no
/// `--frontend-root` to honour and must not refuse because a sibling checkout
/// moved. On a launch the flags sit above the cascade this function has always
/// applied, so an exported `NEURA_MODAL_FRONTEND_ROOT` cannot silence an
/// explicit argument.
fn hosted_roots(context: &WorkspaceContext, args: Option<&StackUpArgs>) -> HostedRoots {
    let env_override = env::var_os(HOSTED_FRONTEND_ROOT_ENV).map(PathBuf::from);
    let member_path = context
        .config
        .members
        .iter()
        .find(|member| member.name == "frontend")
        .map(|member| member.path.as_path());
    HostedRoots::resolve(HostedRootRequest {
        checkout: &context.workspace_root,
        frontend_flag: args.and_then(|args| args.frontend_root.as_deref()),
        frontend_env: env_override.as_deref(),
        frontend_member: member_path,
        harness_flag: args.and_then(|args| args.harness_root.as_deref()),
    })
}

/// The Daytona-only selections `stack up` parsed, carried to the launch.
///
/// Held together rather than passed as four arguments because they are one
/// statement about the sandbox to create, and because the increments that make
/// them act — the dump restore, the preview posture, the snapshot lineage —
/// each read more than one of them.
#[derive(Clone, Debug)]
pub(crate) struct DaytonaLaunchOptions {
    pub(crate) roots: HostedRoots,
    pub(crate) data: HostedDataMode,
    pub(crate) scenario: Option<String>,
    pub(crate) public: bool,
    pub(crate) snapshot: Option<String>,
    pub(crate) desktop: bool,
}

impl DaytonaLaunchOptions {
    fn from_args(roots: HostedRoots, args: &StackUpArgs) -> Self {
        Self {
            roots,
            // Absent means `seed`, the mode every hosted launch has used so
            // far; the flag is an `Option` only so that `--data seed` under a
            // runtime that cannot honour it is still refused rather than
            // silently agreed with.
            data: args.data.unwrap_or(HostedDataMode::Seed),
            scenario: args.scenario.clone(),
            public: args.public,
            snapshot: args.snapshot.clone(),
            // On unless opted out. The founder wants the desktop from day one
            // and it costs seconds after the stack is already serving.
            desktop: !args.no_desktop,
        }
    }

    /// What the launch reports it was told, before anything acts on it.
    fn event(&self) -> serde_json::Value {
        serde_json::json!({
            "frontend_root": self.roots.frontend,
            "harness_root": self.roots.harness,
            "data": self.data.as_str(),
            "scenario": self.scenario,
            "public": self.public,
            "snapshot": self.snapshot,
            "desktop": self.desktop,
        })
    }
}

/// Refuse the Daytona-only selections under any other runtime.
///
/// Named one flag at a time, and refused rather than ignored: a `--public`
/// that parsed under `--runtime modal` and changed nothing would be read as a
/// public sandbox by whoever passed it. `--frontend-root` is deliberately not
/// here — it is the flag spelling of a cascade every hosted runtime already
/// applies.
fn refuse_daytona_only_flags(runtime: RuntimeSelector, args: &StackUpArgs) -> Result<()> {
    if runtime == RuntimeSelector::Daytona {
        return Ok(());
    }
    let named = [
        ("--harness-root", args.harness_root.is_some()),
        ("--data", args.data.is_some()),
        ("--scenario", args.scenario.is_some()),
        ("--public", args.public),
        ("--snapshot", args.snapshot.is_some()),
        ("--no-desktop", args.no_desktop),
    ]
    .into_iter()
    .filter_map(|(flag, present)| present.then_some(flag))
    .collect::<Vec<_>>();
    if named.is_empty() {
        return Ok(());
    }
    Err(StackErrorCode::HostedOperationUnsupported.error(format!(
        "`{flags}` {verb} Daytona-only; `--runtime {runtime}` does not accept {pronoun}",
        flags = named.join("`, `"),
        verb = if named.len() == 1 { "is" } else { "are" },
        runtime = runtime.as_str(),
        pronoun = if named.len() == 1 { "it" } else { "them" },
    )))
}

/// Refuse a `--scenario` the supervisor could not load.
///
/// Parse-time, like the Daytona-only refusal: a pack name outside the
/// supervisor's grammar is FATAL inside the sandbox, and a pack under
/// `--data clone` would be silently ignored because the dump already holds
/// the rows. Either is refused before anything is billed.
fn refuse_unusable_scenario(args: &StackUpArgs) -> Result<()> {
    let Some(pack) = &args.scenario else {
        return Ok(());
    };
    if !repobox_runtime_hosted::supervisor::is_scenario_pack_name(pack) {
        return Err(StackErrorCode::HostedOperationUnsupported.error(format!(
            "`--scenario {pack}` is not a scenario pack name (lowercase letters, digits and hyphens); `neura-admin scenario list` names the packs"
        )));
    }
    if matches!(args.data, Some(HostedDataMode::Clone)) {
        return Err(StackErrorCode::HostedOperationUnsupported.error(
            "`--scenario` loads a pack into an empty database and applies to `--data seed` only; `--data clone` restores a dump instead",
        ));
    }
    Ok(())
}

/// Read the manifest's declared secret paths for the hosted sandbox.
///
/// The environment comes from `data.base_environment`, not a constant, and the
/// descriptors come from `secrets.paths.backend` in declaration order — so a
/// path the manifest declares (notably `/shared`, which holds the
/// `SESSION_COOKIE_PASSWORD` the certified supervisor dereferences) reaches
/// the sandbox, and a `required_keys` entry it declares is enforced.
async fn hosted_secret_bundle(
    context: &WorkspaceContext,
    cancellation: &OperationCancellation,
) -> Result<HostedSecretBundle> {
    if let Some(path) = env::var_os(HOSTED_SECRET_BUNDLE_FILE_ENV) {
        return read_injected_secret_bundle(&PathBuf::from(path));
    }
    let secrets = &context.config.secrets;
    if secrets.source != SecretSource::Infisical {
        return Err(StackErrorCode::HostedSecretSourceUnsupported.error(
            "`--hosted modal` can only compose an Infisical secret bundle for the sandbox",
        ));
    }
    materialize_hosted_infisical_bundles(
        &InfisicalSource,
        &context.config.data.base_environment,
        secrets.paths.backend.descriptors(),
        &secrets.paths.frontend,
        &secrets.bundle_divergence,
        cancellation,
    )
    .await
}

fn read_injected_secret_bundle(path: &Path) -> Result<HostedSecretBundle> {
    let bytes = fs::read(path).map_err(|error| {
        StackErrorCode::SecretBundleFailed.error(format!(
            "could not read the hosted secret bundle file: {error}"
        ))
    })?;
    let variables: BTreeMap<String, String> = serde_json::from_slice(&bytes).map_err(|_| {
        StackErrorCode::SecretBundleFailed
            .error("hosted secret bundle file was not a JSON object of string names and values")
    })?;
    let provenance = variables
        .keys()
        .map(|name| (name.clone(), "injected_bundle_file".to_owned()))
        .collect();
    Ok(HostedSecretBundle {
        variables,
        provenance,
        sources: vec!["injected_bundle_file".to_owned()],
        divergence_routed_names: Vec::new(),
    })
}

/// Refuse `stack restart` for a hosted **Modal** sandbox, and say *why* it is a
/// refusal rather than a missing increment.
///
/// Modal only. A Daytona record never reaches here: the dispatcher sends it to
/// [`restart_hosted_daytona`], which restarts the named service in place. The
/// difference is not a policy choice — Daytona's supervisor is a session
/// command against a filesystem that outlives it, so there is a process to
/// replace; Modal's entrypoint is the sandbox, so there is not.
///
/// ADR 0001 §11 scheduled in-sandbox restart for PR7. Modal's model has no
/// in-place restart primitive: `modal.Sandbox` exposes create, exec,
/// terminate, and wait, so the entrypoint *is* the sandbox and "restart" could
/// only be terminate + create — a **different** sandbox with a new id and new
/// tunnels. §13 already rejected that as v1 restart ("Extra surface; can
/// strand"). The refusal is therefore the shipped answer, not a placeholder,
/// and it names both the two-command replacement and `stack exec`, which is
/// what an agent reaching for "restart" usually actually wants: run something
/// inside the sandbox it already has. Recorded as ADR 0001 deviation A9.
///
/// The test is `hosted_record_for`, not "a record file exists": a reservation
/// stranded by a failed `create` proves no sandbox, and refusing on one would
/// brick host-side `restart` in a workspace that has no sandbox and no reaper
/// to clear the record. That is the same proof the read surfaces, hosted
/// `exec`, and teardown already demand.
fn refuse_hosted_restart(context: &WorkspaceContext, environment: &str) -> Result<()> {
    if let Some(record) = hosted_record_for(context, environment)?
        && record.provider != repobox_runtime_daytona::PROVIDER
    {
        return Err(StackErrorCode::HostedRestartUnsupported.error(format!(
            "a hosted {provider} sandbox is recorded for `{environment}` and {provider} has no in-place restart: a sandbox's entrypoint is the sandbox, so replacing it means terminating this one and creating a new one with a new id and new tunnels",
            provider = record.provider
        )));
    }
    Ok(())
}

fn hosted_db_mode(table: &BindingTable) -> &'static str {
    if table
        .bindings
        .iter()
        .any(|binding| binding.wire.name == "postgres" && binding.wire.mode == BindingMode::Branch)
    {
        SUPERVISOR_DB_XATA
    } else {
        SUPERVISOR_DB_POSTGRES
    }
}

/// Refuse a `stack up` while a hosted sandbox some *other* runtime owns holds
/// this environment.
///
/// Nothing reaps hosted sandboxes, so without this two stacks coexist for one
/// workspace and environment: `stack status` has to pick one to report,
/// `stack down` tears down whichever it finds first, and the sandbox keeps
/// billing behind a stack the agent believes is the whole story. With two
/// hosted runtimes the rule is one runtime **live** per workspace and
/// environment, not merely one of local and hosted: a Modal record and a
/// Daytona launch are as invisible to each other as a Modal record and a local
/// stack, and it is the same fact from the caller's position, so it is the
/// same code.
///
/// `requested` is the runtime about to launch, `None` for local. A record
/// naming the runtime being requested is *not* refused here — the checkout
/// lock governs a second launch onto the same provider, and PR5 makes a
/// stopped Daytona sandbox a resume rather than a refusal.
///
/// The proof is `hosted_record_for`, not "a record file exists": a reservation
/// stranded by a failed `create` describes no sandbox, and blocking a launch
/// on one would brick the workflow in a workspace that has no sandbox and no
/// reaper to clear the record.
fn refuse_launch_over_hosted_sandbox(
    context: &WorkspaceContext,
    environment: &str,
    requested: Option<RuntimeSelector>,
) -> Result<()> {
    let Some(record) = hosted_record_for(context, environment)? else {
        return Ok(());
    };
    // The *recorded* provider, never the requested one: with two hosted
    // runtimes the fact an operator needs is which control plane holds the
    // sandbox `repobox stack down` has to reach.
    let provider = record.provider.clone();
    if requested.is_some_and(|requested| requested.as_str() == provider) {
        return Ok(());
    }
    let starting = requested.map_or_else(
        || "a local stack".to_owned(),
        |requested| format!("a hosted {} sandbox", requested.display_name()),
    );
    Err(StackErrorCode::HostedStackActive.error(format!(
        "a hosted {provider} sandbox is recorded for `{environment}`, so starting {starting} for the same environment would leave two stacks claiming it; run `repobox stack down --environment {environment}` first"
    )))
}

/// Refuse a hosted launch while a live local stack owns this environment.
///
/// The mirror of [`refuse_launch_over_hosted_sandbox`]. The checkout lock
/// already stops a second *hosted* launch from the same checkout, but it says
/// nothing about a local stack, so this is the half of the exclusion that was
/// missing. Liveness is the test, not the presence of `stack/state.json`: a
/// cold state file is leftover metadata, and refusing on it would make a
/// hosted launch impossible until someone ran `stack down` for a stack that is
/// not running.
async fn refuse_launch_over_live_local_stack(
    context: &WorkspaceContext,
    environment: &str,
    requested: RuntimeSelector,
) -> Result<()> {
    let state_path = stack_state_path(context, environment);
    let Some(state) = with_stack_lock(&state_path, || read_stack_state_if_present(&state_path))?
    else {
        return Ok(());
    };
    if local_stack_is_running(context, &state).await? {
        return Err(StackErrorCode::LocalStackActive.error(format!(
            "a local stack is running for `{environment}`, so launching a hosted {} sandbox for the same environment would leave two stacks claiming it",
            requested.display_name()
        )));
    }
    Ok(())
}

/// Refuse `--hosted modal` with Postgres in Branch mode, at plan time.
///
/// `hosted_db_mode` maps Branch to `db_mode=xata`, and the image bake then skips
/// the entire `PostgreSQL` install for that mode. Nothing provisions a Xata branch
/// and nothing injects `DATABASE_URL` (see `insert_database_url`'s wiring-gap
/// note), so the sandbox would boot with no database at all. Refusing before the
/// dry-run branch keeps `--dry-run` from advertising a plan that cannot work.
///
/// This refusal is temporary scaffolding. It replaced a
/// `hosted_xata_database_url_missing` plan *warning*, which let an agent launch
/// a provably database-less sandbox and pay for it. When ADR 0001 §9 wires host
/// Xata provisioning to inject `DATABASE_URL`, this refusal is deleted and the
/// warn-and-launch path returns.
fn refuse_hosted_branch_postgres(table: &BindingTable) -> Result<()> {
    if hosted_db_mode(table) == SUPERVISOR_DB_XATA {
        return Err(StackErrorCode::HostedBranchUnsupported.error(
            "`--hosted modal` with Postgres in `branch` mode would bake a sandbox with no database: the image skips PostgreSQL for host Xata, and host Xata provisioning is not wired into the hosted launch",
        ));
    }
    Ok(())
}

/// Map the resolved binding modes onto the certified supervisor's three axes.
fn hosted_supervisor_contract(table: &BindingTable) -> SupervisorContract {
    SupervisorContract::from_db_mode(hosted_db_mode(table))
}

/// The only value `dev_login_secret_source` can now take on a launch.
///
/// The field reported whether `DEV_LOGIN_SECRET` was derived from the
/// workspace master key or randomized per launch. The dev-login route it
/// belonged to was removed on 2026-09-20 and no such credential is minted any
/// more, so there is nothing left to distinguish.
///
/// The key is **kept and pinned to this value** rather than dropped, because
/// `docs/agent-contract.md` makes `schema_version: 1` an additive-only
/// boundary and says field removal requires a major version. Widening a value
/// set is additive; removing a documented key is not. It is emitted on a
/// launch exactly as before and stays absent on the `--dry-run` preview, which
/// is the shape consumers already handle. Delete it at the next major version.
const DEV_LOGIN_SECRET_SOURCE_NONE: &str = "none";

/// The secret-free `hosted_supervisor_contract` payload.
///
/// Shared by the dry-run preview and the launch so an agent reads the same
/// axes before and after spending. `launched` distinguishes the two, and
/// controls only the deprecated `dev_login_secret_source` key — see that
/// constant. `seed_role` is what the checkout's supervisor script shows about the role
/// the app will hold after seeding — the one supervisor-side property that
/// decides whether the sandbox can answer `200`. It is a report, not a
/// verdict: `unknown` means the host cannot tell from the checkout.
fn hosted_supervisor_contract_event(
    contract: &SupervisorContract,
    seed_role: SeedRole,
    control_names: &[String],
    launched: bool,
) -> serde_json::Value {
    let mut data = serde_json::json!({
        "db_mode": contract.db_mode,
        "data_mode": contract.data_mode,
        "stack": contract.stack,
        "seed_role": seed_role.as_str(),
        "control_names": control_names,
    });
    if launched && let Some(object) = data.as_object_mut() {
        object.insert(
            "dev_login_secret_source".to_owned(),
            serde_json::Value::String(DEV_LOGIN_SECRET_SOURCE_NONE.to_owned()),
        );
    }
    data
}

/// Say out loud that a declared divergence collapses inside one sandbox.
///
/// Locally a `secrets.bundle_divergence` entry keeps the backend copy for
/// every member and hands the frontend copy to the declared member alone. A
/// Modal sandbox runs all of them in one environment, so the frontend copy
/// wins for everybody — including the members the manifest did *not* name.
/// That is the behaviour the certified launcher already has, but it is a
/// difference from the local stack and nothing else reports it.
fn hosted_divergence_warning(
    routed_names: &[String],
    divergence: &BTreeMap<String, String>,
) -> Option<StackWarning> {
    if routed_names.is_empty() {
        return None;
    }
    let mut members = routed_names
        .iter()
        .filter_map(|name| divergence.get(name).cloned())
        .collect::<Vec<_>>();
    members.sort_unstable();
    members.dedup();
    let declared_for = if members.is_empty() {
        "one member".to_owned()
    } else {
        format!("member `{}`", members.join("`, `"))
    };
    Some(StackWarning {
        code: "hosted_bundle_divergence_collapsed".to_owned(),
        message: format!(
            "one sandbox environment cannot split `{names}`: the frontend copy declared for {declared_for} is what every member in the sandbox receives",
            names = routed_names.join(", "),
        ),
        suggestion: Some(
            "Confirm the frontend copy is safe for every member in one process space, or drop the secrets.bundle_divergence entry and align the two Infisical paths."
                .to_owned(),
        ),
    })
}

/// Say out loud what the supervisor will do with the contract it was handed.
///
/// The case below is boot-fatal inside the sandbox and is not something the
/// launcher can repair from here, so it is reported on the plan rather than
/// silently launched into.
///
/// It fires only on **positive** evidence that the checkout asks for a
/// bypass-capable role. It used to fire for every in-sandbox-Postgres plan,
/// which is every hosted plan the launcher will accept — including the one
/// certified consumer whose supervisor mints an RLS-subject role and whose
/// sandbox reaches `200`. A warning that is wrong for the only consumer it
/// describes is a claim the tooling makes that is not true, so what the
/// launcher can actually see is reported as the `seed_role` datum on
/// `hosted_supervisor_contract` and only `superuser` warns. The enforcement
/// was never this warning: it is the app's own fail-closed guard, in the
/// consuming repo.
///
/// The companion `hosted_xata_database_url_missing` warning that used to live
/// here is gone: `refuse_hosted_branch_postgres` now refuses that composition
/// outright, before the dry-run branch, so the warning could never be reached.
/// Both come back together if ADR 0001 §9 wires host Xata provisioning.
fn hosted_supervisor_warnings(
    contract: &SupervisorContract,
    seed_role: SeedRole,
) -> Vec<StackWarning> {
    let mut warnings = Vec::new();
    if contract.uses_in_sandbox_postgres()
        && contract.data_mode == SUPERVISOR_DATA_MODE_SEED
        && seed_role == SeedRole::Superuser
    {
        warnings.push(StackWarning {
            code: "hosted_seed_mode_superuser_role".to_owned(),
            message:
                "this checkout's scripts/modal_neura_start.sh asks for a role that can bypass RLS for `seed` data, and the API refuses to start under one"
                    .to_owned(),
            suggestion: Some(
                "Use a checkout whose scripts/modal_neura_start.sh mints a NOBYPASSRLS app role for seed data, or expect the sandbox entrypoint to exit before the gateway answers."
                    .to_owned(),
            ),
        });
    }
    warnings
}

/// Plan rows for the sandbox environment: names, layer, provenance, secrecy.
///
/// Values never appear. Launcher-generated credentials are `secret: true`;
/// the composition axes are not secrets and are reported as `derived`.
fn hosted_secret_assignments(
    names: &[String],
    provenance: &BTreeMap<String, String>,
) -> Vec<EnvAssignment> {
    names
        .iter()
        .map(|name| EnvAssignment {
            name: name.clone(),
            layer: EnvLayer::Base,
            source: if is_supervisor_generated(name) {
                "generated".to_owned()
            } else if is_supervisor_control(name) {
                "derived".to_owned()
            } else {
                provenance
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| "infisical".to_owned())
            },
            build_arg: false,
            secret: !is_supervisor_control(name) || is_supervisor_generated(name),
        })
        .collect()
}

/// What one `stack down` proved, summed over every provider that held a record.
///
/// Per-provider [`repobox_runtime_hosted::runtime::Termination`]s carry no lock state
/// because the checkout lock is provider-free; this is where the one release
/// this teardown performed is joined back onto what it cleared.
struct HostedTermination {
    deleted: Vec<String>,
    /// Launch ids whose sandbox was stopped and whose record was kept, which
    /// is Daytona's whole teardown. Counted as terminated and reported under
    /// its own event, because a stopped sandbox's record is still the handle
    /// the next `stack up` resumes.
    stopped: Vec<String>,
    unreaped: Vec<UnreapedSandbox>,
    lock_released: bool,
    /// Why the checkout lock was or was not removed. `lock_released` is the
    /// boolean shorthand; this says which of the four not-removed cases it
    /// was, which is what an agent's next move depends on.
    lock_release: HostedCheckoutLockRelease,
}

async fn terminate_hosted_modal_stub(
    cli: &Cli,
    output: &Output,
    context: &WorkspaceContext,
    environment: &str,
    force: bool,
    delete: bool,
) -> Result<()> {
    let records = hosted_records_for(context, environment)?;
    let runtimes = hosted_runtimes(context, environment);
    // Two records naming different providers is two live sandboxes, so the
    // teardown runs per provider present rather than picking one. The checkout
    // lock is released exactly once afterwards: it is keyed on the worktree,
    // not on a provider, and an unproven terminate returns above and keeps it.
    let termination = if cli.dry_run {
        None
    } else {
        let mut deleted = Vec::new();
        let mut stopped = Vec::new();
        let mut unreaped = Vec::new();
        for runtime in runtimes.holding_records(&records)? {
            // `--delete` is only meaningful for a runtime whose `down` stops.
            // Routed on the provider the record named, never on argv: a Modal
            // record in the same environment must still be terminated the one
            // way Modal can be.
            let terminated = if delete && runtime.provider() == repobox_runtime_daytona::PROVIDER {
                daytona_runtime(context, environment)
                    .delete_records(true)
                    .await?
            } else {
                runtime.terminate_records(force).await?
            };
            deleted.extend(terminated.deleted);
            stopped.extend(terminated.stopped);
            unreaped.extend(terminated.unreaped);
        }
        let lock_release = HostedCheckoutLock::release_checkout_owned_by(
            &context.paths,
            &context.workspace_root,
            environment,
            force,
        )?;
        Some(HostedTermination {
            deleted,
            stopped,
            unreaped,
            lock_released: lock_release.removed(),
            lock_release,
        })
    };
    for launch_id in termination.iter().flat_map(|it| &it.deleted) {
        output.stream(
            "hosted_record_deleted",
            &serde_json::json!({ "launch_id": launch_id }),
        )?;
    }
    // A distinct event, never folded into `hosted_record_deleted`: this record
    // is still on disk and is what the next `stack up` resumes.
    for launch_id in termination.iter().flat_map(|it| &it.stopped) {
        output.stream(
            "hosted_record_stopped",
            &serde_json::json!({ "launch_id": launch_id }),
        )?;
    }
    let unreaped = termination
        .as_ref()
        .map_or(0, |termination| termination.unreaped.len());
    let terminated = termination.as_ref().map_or(0, |termination| {
        termination.deleted.len() + termination.stopped.len() + unreaped
    });
    let lock_released = termination
        .as_ref()
        .is_some_and(|termination| termination.lock_released);
    for sandbox in termination.iter().flat_map(|it| &it.unreaped) {
        output.stream(
            "hosted_sandbox_unreaped",
            &serde_json::json!({
                "launch_id": sandbox.launch_id,
                "sandbox_id": sandbox.sandbox_id,
                "sandbox_name": sandbox.sandbox_name,
                "reason": sandbox.reason,
                "forced": true,
            }),
        )?;
    }
    // Read the filesystem back rather than trusting the teardown's own report:
    // `held` is the state an agent will act on next.
    let lock_still_held = termination.is_some()
        && HostedCheckoutLock::is_held(&context.paths, &context.workspace_root);
    let lock_release = termination
        .as_ref()
        .map(|termination| termination.lock_release);
    if let Some(release) = lock_release {
        output.stream(
            "hosted_checkout_lock",
            &serde_json::json!({ "held": lock_still_held, "release": release.as_str() }),
        )?;
    }
    let lock_superseded = lock_release == Some(HostedCheckoutLockRelease::Superseded);
    output.mutation(
        "stack down",
        &serde_json::json!({
            "workspace": context.config.workspace.name,
            "environment": environment,
            "stopped": !cli.dry_run,
        }),
        if cli.dry_run {
            "hosted stack shutdown validated; no sandbox was terminated"
        } else if unreaped > 0 {
            "hosted Modal record and checkout lock cleared by --force; the sandbox was not proven terminated and may run until its TTL"
        } else if terminated == 0 && lock_released {
            // No record existed: say so rather than claim a termination that
            // never happened.
            "hosted Modal checkout lock released; no launch record remained to terminate"
        } else if lock_superseded {
            // A newer launch took the checkout while this teardown ran. Its
            // lock is not ours to clear, and saying "terminated" would imply
            // this environment is now free when a live launch owns it.
            "hosted Modal records cleared, but the checkout lock now belongs to a newer launch and was left alone"
        } else if terminated == 0 && lock_still_held {
            // The only way to get here is a lock this teardown was not allowed
            // to clear: its owning environment could not be read. Claiming a
            // termination would send the agent to `stack up`, which the lock
            // still refuses.
            "hosted Modal checkout lock kept: its owning environment could not be read, so re-run with --force to clear it"
        } else {
            "hosted Modal sandbox terminated"
        },
        // No `--detach`: it buys nothing under `--hosted modal` (the sandbox is
        // detached either way) and suggesting it implies a fire-and-forget
        // launch that no longer exists.
        Some(format!(
            "repobox stack up --hosted modal --environment {environment} --yes"
        )),
        Some("relaunch the hosted Modal stub".to_owned()),
    )
}

fn postgres_would_be_shared(config: &WorkspaceConfig, args: &StackUpArgs) -> bool {
    let Some(postgres) = config.state.get("postgres") else {
        return false;
    };
    if args.shared.iter().any(|name| name == "postgres") {
        return true;
    }
    if args
        .local
        .iter()
        .chain(args.branch.iter())
        .chain(args.off.iter())
        .any(|name| name == "postgres")
    {
        return false;
    }
    workspace_mode_to_wire(postgres.default_mode) == BindingMode::Shared
}

/// The hosted runtime block for a plan or status that has no launch record.
///
/// Ids and URLs are JSON `null` and readiness is `not_checked` — a dry-run has
/// created nothing and probed nothing.
fn hosted_runtime_info(selector: RuntimeSelector) -> HostedRuntimeInfo {
    HostedRuntimeInfo {
        // The record's `provider` and this plan's `driver` are the same token
        // by construction, so a plan and the record it becomes can never name
        // different providers.
        driver: selector.as_str().to_owned(),
        location: "sandbox".to_owned(),
        sandbox_id: None,
        sandbox_name: None,
        gateway_url: None,
        minio_url: None,
        readiness: HostedReadiness::NotChecked,
    }
}

/// The hosted runtime block for a launch that really happened.
///
/// The launch record already holds the sandbox identity and both https tunnels,
/// so plan, status, and list envelopes carry the real gateway instead of the
/// four hard-coded `null`s the audit found (stack.rs:1037-1049 on main).
fn hosted_runtime_info_from_record(
    record: &HostedRecord,
    readiness: HostedReadiness,
) -> HostedRuntimeInfo {
    HostedRuntimeInfo {
        driver: record.provider.clone(),
        location: "sandbox".to_owned(),
        sandbox_id: record.sandbox_id.clone(),
        sandbox_name: Some(record.sandbox_name.clone()),
        gateway_url: record.gateway_url().map(str::to_owned),
        minio_url: record.minio_url().map(str::to_owned),
        readiness,
    }
}

/// Rewrite binding URLs so a hosted plan advertises the sandbox gateway.
///
/// Under `--hosted modal` nothing listens on this laptop and no code binding
/// talks to preprod, so a `http://127.0.0.1:8000` or `https://api.preprod...`
/// row in the envelope is a lie an agent will act on. ADR 0001 §5 fixes the
/// mapping: `web` is the gateway root, `api` is `{gateway}/api-backend/`, the
/// object store is the `:9000` presign tunnel, and everything else that only
/// ever answered on sandbox loopback becomes `null`.
fn apply_hosted_gateway_urls(table: &mut BindingTable, gateway: Option<&str>, minio: Option<&str>) {
    for binding in &mut table.bindings {
        if binding.wire.mode == BindingMode::Off {
            continue;
        }
        let rewritten = match binding.wire.name.as_str() {
            "web" => gateway.map(|gateway| format!("{}/", gateway.trim_end_matches('/'))),
            "api" => {
                gateway.map(|gateway| format!("{}/api-backend/", gateway.trim_end_matches('/')))
            }
            "blob" | "minio" | "storage" => minio.map(str::to_owned),
            _ => None,
        };
        binding.wire.url = rewritten;
    }
}

/// Validate only the five explicit mode vectors parsed by `stack up`.
///
/// Environment selections, manifest defaults, guards, and precedence belong to
/// P1B-1's resolver and are intentionally not consulted here.
pub fn validate_explicit_mode_flags(config: &WorkspaceConfig, args: &StackUpArgs) -> Result<()> {
    let explicit = [
        (BindingMode::Shared, args.shared.as_slice()),
        (BindingMode::Local, args.local.as_slice()),
        (BindingMode::Branch, args.branch.as_slice()),
        (BindingMode::Hosted, args.hosted.as_slice()),
        (BindingMode::Image, args.image.as_slice()),
        (BindingMode::Off, args.off.as_slice()),
    ];

    for (_, names) in explicit {
        for name in names {
            if !config.bindings.contains_key(name) && !config.state.contains_key(name) {
                return Err(StackErrorCode::UnknownBinding.error(format!(
                    "binding `{name}` is not declared in {}",
                    workspace::WORKSPACE_FILE_NAME
                )));
            }
        }
    }

    let mut selected = BTreeMap::new();
    for (mode, names) in explicit {
        for name in names {
            if let Some(previous) = selected.insert(name.as_str(), mode)
                && previous != mode
            {
                return Err(StackErrorCode::ConflictingModeFlags.error(format!(
                    "binding `{name}` was selected by both `--{}` and `--{}`",
                    mode_name(previous),
                    mode_name(mode)
                )));
            }
        }
    }

    for (name, mode) in selected {
        if config.state.contains_key(name) && mode == BindingMode::Image {
            return Err(image_mode_illegal_for_state(name));
        }
        let illegal = (config.bindings.contains_key(name) && mode == BindingMode::Branch)
            || (config.state.contains_key(name) && mode == BindingMode::Hosted);
        if illegal {
            let kind = if config.bindings.contains_key(name) {
                "code"
            } else {
                "state"
            };
            return Err(StackErrorCode::IllegalModeForKind.error(format!(
                "{kind} binding `{name}` cannot use mode `{}`",
                mode_name(mode)
            )));
        }
    }

    Ok(())
}

const fn mode_name(mode: BindingMode) -> &'static str {
    match mode {
        BindingMode::Shared => "shared",
        BindingMode::Local => "local",
        BindingMode::Branch => "branch",
        BindingMode::Hosted => "hosted",
        BindingMode::Image => "image",
        BindingMode::Off => "off",
    }
}

const fn is_local_workload(mode: BindingMode) -> bool {
    matches!(mode, BindingMode::Local | BindingMode::Image)
}

fn image_mode_illegal_for_state(name: &str) -> RepoboxError {
    StackErrorCode::ImageModeIllegalForState
        .error(format!("state binding `{name}` cannot use mode `image`"))
}

fn explicit_mode_selections(args: &StackUpArgs) -> Result<BTreeMap<String, BindingMode>> {
    let mut selections = BTreeMap::new();
    for (mode, names) in [
        (BindingMode::Shared, args.shared.as_slice()),
        (BindingMode::Local, args.local.as_slice()),
        (BindingMode::Branch, args.branch.as_slice()),
        (BindingMode::Hosted, args.hosted.as_slice()),
        (BindingMode::Image, args.image.as_slice()),
        (BindingMode::Off, args.off.as_slice()),
    ] {
        for name in names {
            insert_mode_selection(&mut selections, name, mode, "explicit mode flags")?;
        }
    }
    Ok(selections)
}

fn environment_mode_selections(
    local: Option<&str>,
    branch: Option<&str>,
    image: Option<&str>,
) -> Result<BTreeMap<String, BindingMode>> {
    let mut selections = BTreeMap::new();
    for (variable, mode, value) in [
        ("REPOBOX_LOCAL", BindingMode::Local, local),
        ("REPOBOX_BRANCH", BindingMode::Branch, branch),
        ("REPOBOX_IMAGE", BindingMode::Image, image),
    ] {
        let Some(value) = value else {
            continue;
        };
        for name in value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            insert_mode_selection(&mut selections, name, mode, variable)?;
        }
    }
    Ok(selections)
}

fn environment_mode_selections_from_os() -> Result<BTreeMap<String, BindingMode>> {
    let local = env::var_os("REPOBOX_LOCAL").map(|value| value.to_string_lossy().into_owned());
    let branch = env::var_os("REPOBOX_BRANCH").map(|value| value.to_string_lossy().into_owned());
    let image = env::var_os("REPOBOX_IMAGE").map(|value| value.to_string_lossy().into_owned());
    environment_mode_selections(local.as_deref(), branch.as_deref(), image.as_deref())
}

fn pin_image_bindings(manifest: &WorkspaceConfig, table: &mut BindingTable) -> Result<()> {
    for binding in &mut table.bindings {
        if binding.wire.mode != BindingMode::Image {
            continue;
        }
        if binding.wire.kind != BindingKind::Code {
            return Err(image_mode_illegal_for_state(&binding.wire.name));
        }
        let config = manifest.bindings.get(&binding.wire.name).ok_or_else(|| {
            StackErrorCode::ImageReferenceIncomplete.error(format!(
                "code binding `{}` has no image block in {}",
                binding.wire.name,
                workspace::WORKSPACE_FILE_NAME
            ))
        })?;
        let image = config.image.as_ref().ok_or_else(|| {
            StackErrorCode::ImageReferenceIncomplete.error(format!(
                "code binding `{}` has no image block in {}",
                binding.wire.name,
                workspace::WORKSPACE_FILE_NAME
            ))
        })?;
        image.validate(&binding.wire.name)?;
        let digest = resolve_image_digest(image)?;
        binding.wire.image_digest = Some(digest);
    }
    Ok(())
}

/// How much of the child environment is known at a given build-argument audit.
///
/// `stack up` audits twice: once from the manifest alone (before secrets are
/// materialized) and once against the resolved child environment. Only the
/// second pass can tell "this `build_arg` has no value" apart from "this
/// `build_arg` has no value *yet*", so only the second pass refuses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BuildArgAudit {
    Manifest,
    Resolved,
}

fn enforce_pinned_image_build_args(
    manifest: &WorkspaceConfig,
    table: &BindingTable,
    resolved_env: Option<&BTreeMap<String, String>>,
    master_key: Option<&str>,
) -> Result<()> {
    let audit = if resolved_env.is_some() {
        BuildArgAudit::Resolved
    } else {
        BuildArgAudit::Manifest
    };
    for binding in &table.bindings {
        if binding.wire.mode != BindingMode::Image {
            continue;
        }
        let Some(digest) = binding.wire.image_digest.as_deref() else {
            continue;
        };
        let Some(config) = manifest.bindings.get(&binding.wire.name) else {
            continue;
        };
        let Some(image) = config.image.as_ref() else {
            continue;
        };
        let resolved = resolve_image_build_arg_values(
            config,
            manifest,
            &table.environment,
            resolved_env,
            master_key,
            audit,
        )?;
        enforce_image_build_arg_match(config, image, digest, &resolved, audit)?;
    }
    Ok(())
}

fn resolve_image_build_arg_values(
    binding: &workspace::BindingConfig,
    manifest: &WorkspaceConfig,
    environment: &str,
    resolved_env: Option<&BTreeMap<String, String>>,
    master_key: Option<&str>,
    audit: BuildArgAudit,
) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for (name, config) in &binding.env {
        if !config.build_arg {
            continue;
        }
        if let Some(value) = resolved_env.and_then(|variables| variables.get(name)) {
            values.insert(name.clone(), value.clone());
            continue;
        }
        if let Some(value) = config.value.as_deref() {
            // A `{binding.url}`-style value only becomes concrete once it is
            // expanded against the resolved binding table. Comparing the raw
            // template with the image's baked value would report a mismatch
            // that says nothing about the image, so leave it to the resolved
            // pass, which reads the expanded value out of the environment.
            if !build_arg_value_is_unexpanded_template(value) {
                values.insert(name.clone(), value.to_owned());
            }
            continue;
        }
        if config.generated.is_some() {
            // The manifest pass runs before the master key is materialized, so
            // a generated build_arg is simply not derivable yet; refusing here
            // would fail every `--image` start that bakes a generated secret.
            let Some(master_key) = master_key.filter(|value| !value.is_empty()) else {
                if audit == BuildArgAudit::Manifest {
                    continue;
                }
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "workspace_master_key_missing",
                    "REPOBOX_WORKSPACE_MASTER_KEY is absent from preprod:/repobox and the local cache",
                )
                .with_suggestion(
                    "Run `infisical run --env=preprod --path=/repobox -- repobox stack up --no-input` so the machine identity can supply the workspace master key.",
                ));
            };
            values.insert(
                name.clone(),
                derive_stable_secret(
                    master_key.as_bytes(),
                    manifest.workspace.id,
                    environment,
                    name,
                ),
            );
        }
    }
    Ok(values)
}

/// True when a manifest `value` still carries `{...}` template references, so
/// its final form is unknowable until the binding table expands it.
///
/// A value that parses as a JSON literal is not a template, matching how
/// [`expand_template_value`] classifies the same input.
fn build_arg_value_is_unexpanded_template(value: &str) -> bool {
    let trimmed = value.trim_start();
    if matches!(trimmed.as_bytes().first(), Some(b'{' | b'['))
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
    {
        return false;
    }
    value.contains('{')
}

fn image_binding_services(
    manifest: &WorkspaceConfig,
    table: &BindingTable,
    environment: &StackEnvironment,
) -> Result<Vec<ImageBindingService>> {
    let mut services = Vec::new();
    for binding in &table.bindings {
        if binding.wire.mode != BindingMode::Image {
            continue;
        }
        let digest = binding.wire.image_digest.as_deref().ok_or_else(|| {
            StackErrorCode::ImageDigestUnresolved.error(format!(
                "image binding `{}` has no pinned digest",
                binding.wire.name
            ))
        })?;
        let config = manifest.bindings.get(&binding.wire.name).ok_or_else(|| {
            StackErrorCode::ImageReferenceIncomplete.error(format!(
                "code binding `{}` has no image block in {}",
                binding.wire.name,
                workspace::WORKSPACE_FILE_NAME
            ))
        })?;
        let image = config.image.as_ref().ok_or_else(|| {
            StackErrorCode::ImageReferenceIncomplete.error(format!(
                "code binding `{}` has no image block in {}",
                binding.wire.name,
                workspace::WORKSPACE_FILE_NAME
            ))
        })?;
        services.push(ImageBindingService {
            name: binding.wire.name.clone(),
            registry: image.registry.trim().to_owned(),
            repository: image.repository.trim().to_owned(),
            digest: digest.to_owned(),
            // Container workloads are member-scoped exactly like local execs,
            // so they resolve their environment the same way.
            environment: environment_for_member(environment, binding.wire.member.as_deref()),
            published_port: binding
                .wire
                .url
                .as_deref()
                .and_then(published_port_from_binding_url),
        });
    }
    Ok(services)
}

fn published_port_from_binding_url(url: &str) -> Option<u16> {
    url::Url::parse(url).ok().and_then(|parsed| parsed.port())
}

/// The Compose project that owns this workspace's image-binding containers.
///
/// Deliberately *not* `provider_branch_name`: the local-state supervisor owns a
/// managed Compose project under that exact name, and an image-binding start is
/// unmanaged, so it passes `--remove-orphans`. Sharing one project would make
/// starting an image binding prune the local state containers — a service that
/// project owns but this Compose file never declares.
fn image_binding_project_name(context: &WorkspaceContext, environment: &str) -> Result<String> {
    Ok(format!(
        "{}-img",
        provider_branch_name(context.config.workspace.id, environment)?
    ))
}

fn compose_runtime_for_image_bindings(
    context: &WorkspaceContext,
    environment: &str,
    services: Vec<ImageBindingService>,
) -> Result<ComposeRuntime> {
    let project_name = image_binding_project_name(context, environment)?;
    Ok(ComposeRuntime::new(
        &context.workspace_root,
        Vec::new(),
        Vec::new(),
        project_name,
        BTreeSet::new(),
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .with_image_bindings(services))
}

/// Build the Compose runtime for this table's image bindings, before starting
/// it, so the caller holds the handle that can stop whatever the start leaves
/// behind.
fn image_binding_runtime(
    context: &WorkspaceContext,
    table: &BindingTable,
    environment: &StackEnvironment,
) -> Result<Option<ComposeRuntime>> {
    let services = image_binding_services(&context.config, table, environment)?;
    if services.is_empty() {
        return Ok(None);
    }
    Ok(Some(compose_runtime_for_image_bindings(
        context,
        &table.environment,
        services,
    )?))
}

/// Unwind a launch that failed once the image runtime was started.
///
/// The container is stopped *before* the durable state that records it is
/// removed. If that stop fails the container is still running, so the Native
/// supervisors and the Compose group are reconciled without discarding the
/// state — a later `repobox stack down` is then still able to reach the
/// container.
///
/// Returns the stop result and the rollback result separately so the caller
/// keeps its existing cancel-then-drain ordering and error precedence.
async fn unwind_started_image_launch(
    state_path: &Path,
    invocation_identity: &StackInvocationIdentity,
    image_runtime: Option<&ComposeRuntime>,
    runtime: Option<&RuntimeSupervisor>,
    cancellation: &OperationCancellation,
) -> (Result<()>, Result<()>) {
    // The image runtime started last, so it unwinds first.
    let stopped = stop_started_image_runtime(image_runtime).await;
    let cleanup = if stopped.is_ok() {
        cleanup_failed_stack_launch(state_path, invocation_identity, runtime, cancellation).await
    } else {
        let process_cleanup =
            match stop_registered_supervisors(state_path, invocation_identity).await {
                // The supervisors are stopped, so their journal records now
                // describe processes that are gone — and `stack down` refuses to
                // touch a journaled supervisor it cannot prove ownership of, which
                // would block the very retry this state was kept for. Dropping the
                // records leaves a state whose only live resource is the container.
                Ok(true) => forget_registered_processes(state_path, invocation_identity),
                Ok(false) => Ok(()),
                Err(error) => Err(error),
            };
        let runtime_cleanup =
            cleanup_runtime_supervisor(state_path, invocation_identity, runtime, cancellation)
                .await;
        combined_rollback_outcome(process_cleanup, runtime_cleanup)
    };
    (stopped, cleanup)
}

/// Stop exactly the image containers this invocation started.
///
/// A failed `stack up` cleans up its native supervisors; without this the
/// digest-pinned Compose container started moments earlier would survive the
/// failure and keep serving a stack that never came up.
async fn stop_started_image_runtime(runtime: Option<&ComposeRuntime>) -> Result<()> {
    match runtime {
        Some(runtime) => runtime.stop_quiet().await,
        None => Ok(()),
    }
}

fn image_runtime_from_persisted_status(
    context: &WorkspaceContext,
    status: &StackStatus,
) -> Result<Option<ComposeRuntime>> {
    image_runtime_from_persisted_status_inner(context, status, true)
}

/// Reconstruct the image Compose project for `stack list` even when the
/// current manifest no longer has that binding's `image:` block.
///
/// `stack down` must still refuse (`image_reference_incomplete`) so a live
/// container is not reported stopped. Inventory only needs the project name
/// and the persisted digest to run `docker compose ps`.
fn image_runtime_for_local_inventory(
    context: &WorkspaceContext,
    status: &StackStatus,
) -> Result<Option<ComposeRuntime>> {
    image_runtime_from_persisted_status_inner(context, status, false)
}

fn image_runtime_from_persisted_status_inner(
    context: &WorkspaceContext,
    status: &StackStatus,
    require_manifest_image: bool,
) -> Result<Option<ComposeRuntime>> {
    let mut services = Vec::new();
    for binding in &status.bindings {
        if binding.binding.mode != BindingMode::Image {
            continue;
        }
        let Some(digest) = binding.binding.image_digest.as_deref() else {
            continue;
        };
        let image = context
            .config
            .bindings
            .get(&binding.binding.name)
            .and_then(|config| config.image.as_ref());
        let (registry, repository) = match image {
            Some(image) => (
                image.registry.trim().to_owned(),
                image.repository.trim().to_owned(),
            ),
            None if require_manifest_image => {
                // The stack state says this container is running, and the
                // manifest that described it is gone. Skipping would report a
                // clean `stack down` over a live container; refusing here
                // leaves the stack state on disk so a restored manifest can
                // still stop it.
                return Err(StackErrorCode::ImageReferenceIncomplete.error(format!(
                    "image binding `{}` is recorded in the stack state but {} no longer describes its image; the stack state was kept so its container is not abandoned",
                    binding.binding.name,
                    workspace::WORKSPACE_FILE_NAME
                )));
            }
            None => (
                // Inventory only needs a parseable Compose project for
                // `docker compose -p <image-project> ps`. Binding names are
                // not OCI repositories (uppercase / underscore are legal
                // workspace names), so this reference is a constant.
                "example.com".to_owned(),
                "repobox-inventory".to_owned(),
            ),
        };
        services.push(ImageBindingService {
            name: binding.binding.name.clone(),
            registry,
            repository,
            digest: digest.to_owned(),
            environment: BTreeMap::new(),
            published_port: binding
                .binding
                .url
                .as_deref()
                .and_then(published_port_from_binding_url),
        });
    }
    if services.is_empty() {
        return Ok(None);
    }
    Ok(Some(compose_runtime_for_image_bindings(
        context,
        &status.environment,
        services,
    )?))
}

async fn stop_image_bindings_from_status(
    context: &WorkspaceContext,
    status: &StackStatus,
) -> Result<()> {
    match image_runtime_from_persisted_status(context, status)? {
        Some(runtime) => runtime.stop_quiet().await,
        None => Ok(()),
    }
}

fn resolve_image_digest(image: &workspace::ImageBindingConfig) -> Result<String> {
    if let Some(digest) = image
        .digest
        .as_deref()
        .map(str::trim)
        .filter(|digest| !digest.is_empty())
    {
        return Ok(workspace::normalize_image_digest(digest));
    }
    let tag = image
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| {
            StackErrorCode::ImageReferenceIncomplete.error("image block requires a tag or digest")
        })?;
    let reference = format!(
        "{}/{}:{tag}",
        image.registry.trim(),
        image.repository.trim()
    );
    inspect_image_digest(&reference)
}

fn inspect_image_digest(reference: &str) -> Result<String> {
    let output = std::process::Command::new("docker")
        .args([
            "buildx",
            "imagetools",
            "inspect",
            reference,
            "--format",
            "{{.Manifest.Digest}}",
        ])
        .output()
        .map_err(|error| image_digest_unresolved(reference, error))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(classify_image_inspect_failure(reference, &stderr));
    }
    let digest = String::from_utf8_lossy(&output.stdout);
    let digest = digest.trim();
    if digest.is_empty() {
        return Err(image_digest_unresolved(
            reference,
            "image inspect returned an empty digest",
        ));
    }
    Ok(workspace::normalize_image_digest(digest))
}

fn inspect_image_build_args(
    image: &workspace::ImageBindingConfig,
    digest: &str,
) -> Result<BTreeMap<String, String>> {
    let reference = format!(
        "{}/{}@{}",
        image.registry.trim(),
        image.repository.trim(),
        digest
    );
    let output = std::process::Command::new("docker")
        .args([
            "buildx",
            "imagetools",
            "inspect",
            &reference,
            "--format",
            "{{json .Image}}",
        ])
        .output()
        .map_err(|error| image_digest_unresolved(&reference, error))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(classify_image_inspect_failure(&reference, &stderr));
    }
    Ok(parse_image_build_args(&output.stdout))
}

fn parse_image_build_args(raw: &[u8]) -> BTreeMap<String, String> {
    let value: serde_json::Value = serde_json::from_slice(raw).unwrap_or(serde_json::Value::Null);
    if image_inspect_is_raw_manifest(&value) {
        return BTreeMap::new();
    }
    let Some(config) = image_inspect_config(&value) else {
        return BTreeMap::new();
    };
    let mut baked = BTreeMap::new();
    if let Some(env) = config
        .get("Env")
        .or_else(|| config.get("env"))
        .and_then(serde_json::Value::as_array)
    {
        for entry in env {
            let Some(entry) = entry.as_str() else {
                continue;
            };
            if let Some((name, value)) = entry.split_once('=') {
                baked.insert(name.to_owned(), value.to_owned());
            }
        }
    }
    if let Some(labels) = config
        .get("Labels")
        .or_else(|| config.get("labels"))
        .and_then(serde_json::Value::as_object)
    {
        for (key, value) in labels {
            let Some(name) = key.strip_prefix("org.repobox.build_arg.") else {
                continue;
            };
            let Some(value) = value.as_str() else {
                continue;
            };
            baked
                .entry(name.to_owned())
                .or_insert_with(|| value.to_owned());
        }
    }
    baked
}

fn image_inspect_is_raw_manifest(value: &serde_json::Value) -> bool {
    let Some(config) = value.get("config").or_else(|| value.get("Config")) else {
        return false;
    };
    config.get("mediaType").is_some()
        && config.get("digest").is_some()
        && config.get("Env").is_none()
        && config.get("env").is_none()
        && config.get("Labels").is_none()
        && config.get("labels").is_none()
}

fn image_inspect_config(value: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(config) = value.get("config").or_else(|| value.get("Config"))
        && (config.get("Env").is_some()
            || config.get("env").is_some()
            || config.get("Labels").is_some()
            || config.get("labels").is_some())
    {
        return Some(config);
    }
    if value.get("Env").is_some()
        || value.get("env").is_some()
        || value.get("Labels").is_some()
        || value.get("labels").is_some()
    {
        return Some(value);
    }
    None
}

fn enforce_image_build_arg_match(
    binding: &workspace::BindingConfig,
    image: &workspace::ImageBindingConfig,
    digest: &str,
    resolved_values: &BTreeMap<String, String>,
    audit: BuildArgAudit,
) -> Result<()> {
    let build_args = binding
        .env
        .iter()
        .filter(|(_, value)| value.build_arg)
        .collect::<Vec<_>>();
    if build_args.is_empty() {
        return Ok(());
    }
    let baked = inspect_image_build_args(image, digest)?;
    compare_image_build_args(binding, &baked, resolved_values, audit)
}

fn compare_image_build_args(
    binding: &workspace::BindingConfig,
    baked: &BTreeMap<String, String>,
    resolved_values: &BTreeMap<String, String>,
    audit: BuildArgAudit,
) -> Result<()> {
    let mut redactor = repobox_core::redaction::SecretRedactor::default();
    for name in binding
        .env
        .iter()
        .filter(|(_, value)| value.build_arg)
        .map(|(name, _)| name)
    {
        // `resolve_image_build_arg_values` is the single source of truth for
        // what this stack would actually pass; falling back to the raw manifest
        // value here would compare an unexpanded template.
        let resolved = resolved_values.get(name).cloned();
        let expected = baked.get(name);
        let Some(expected) = expected else {
            return Err(StackErrorCode::ImageBuildArgMismatch.error(format!(
                "build_arg `{name}` has no baked image config value and no explicit manifest expectation"
            )));
        };
        let Some(resolved) = resolved else {
            // Once the child environment is resolved, a declared build_arg with
            // no value anywhere cannot be proven equal to what the image baked,
            // so the pinned image is refused instead of started unverified.
            if audit == BuildArgAudit::Manifest {
                continue;
            }
            return Err(StackErrorCode::ImageBuildArgMismatch.error(format!(
                "build_arg `{name}` resolves to no value in this environment but the pinned image baked one"
            )));
        };
        redactor.add(&resolved);
        redactor.add(expected);
        if resolved != *expected {
            return Err(StackErrorCode::ImageBuildArgMismatch.error(format!(
                "build_arg `{name}` resolved to `{}` but the pinned image baked `{}`",
                redactor.redact(&resolved),
                redactor.redact(expected)
            )));
        }
    }
    Ok(())
}

fn classify_image_inspect_failure(reference: &str, stderr: &str) -> RepoboxError {
    let lowered = stderr.to_ascii_lowercase();
    if lowered.contains("unauthorized")
        || lowered.contains("authentication")
        || lowered.contains("denied")
        || lowered.contains("forbidden")
        || lowered.contains("401")
        || lowered.contains("403")
    {
        return StackErrorCode::ImageRegistryUnauthenticated
            .error(format!("registry rejected credentials for `{reference}`"));
    }
    image_digest_unresolved(reference, stderr.trim())
}

fn image_digest_unresolved(reference: &str, detail: impl std::fmt::Display) -> RepoboxError {
    StackErrorCode::ImageDigestUnresolved.error(format!(
        "could not resolve a digest for `{reference}`: {detail}"
    ))
}

fn insert_mode_selection(
    selections: &mut BTreeMap<String, BindingMode>,
    name: &str,
    mode: BindingMode,
    source: &str,
) -> Result<()> {
    if let Some(previous) = selections.insert(name.to_owned(), mode)
        && previous != mode
    {
        return Err(StackErrorCode::ConflictingModeFlags.error(format!(
            "binding `{name}` has conflicting `{}` and `{}` selections in {source}",
            mode_name(previous),
            mode_name(mode)
        )));
    }
    Ok(())
}

/// Apply the binding mode precedence `flag > env > guard > manifest`.
///
/// P1B-2 fills the guard slot by mutating the returned internal rows after
/// selection. Keeping this as the only flag/environment/default resolver
/// prevents later packages from losing mode provenance.
fn resolve_modes(
    manifest: &WorkspaceConfig,
    environment: &str,
    selections: &ModeSelections,
    confirmed: bool,
) -> Result<BindingTable> {
    resolve_modes_with_hosted_runtime(manifest, environment, selections, confirmed, None)
}

fn resolve_modes_with_hosted_runtime(
    manifest: &WorkspaceConfig,
    environment: &str,
    selections: &ModeSelections,
    confirmed: bool,
    hosted_runtime: Option<RuntimeSelector>,
) -> Result<BindingTable> {
    let mut table = resolve_selected_modes(manifest, environment, selections)?;
    apply_hosted_runtime_to_table(manifest, &mut table, hosted_runtime);
    finish_mode_resolution(manifest, table, selections, confirmed)
}

fn resolve_selected_modes(
    manifest: &WorkspaceConfig,
    environment: &str,
    selections: &ModeSelections,
) -> Result<BindingTable> {
    validate_environment_name(environment)?;
    validate_selection_names(manifest, selections)?;

    let namespace = namespace_prefix(manifest.workspace.id, environment)?;
    let isolation = IsolationPlan {
        namespace: namespace.clone(),
        namespace_env: BTreeMap::new(),
    };

    let mut bindings = Vec::with_capacity(manifest.bindings.len() + manifest.state.len());
    for (name, binding) in &manifest.bindings {
        let (mode, mode_source) = selected_mode(name, BindingMode::Shared, selections);
        validate_mode_for_kind(name, BindingKind::Code, mode)?;

        let (url, health) = match mode {
            BindingMode::Shared => binding
                .shared
                .as_ref()
                .map(|endpoint| (Some(endpoint.url.clone()), endpoint.health.clone()))
                .unwrap_or_default(),
            BindingMode::Local | BindingMode::Image => binding
                .local
                .as_ref()
                .map(|recipe| (recipe.url.clone(), recipe.health.clone()))
                .unwrap_or_default(),
            BindingMode::Branch | BindingMode::Hosted | BindingMode::Off => (None, None),
        };
        let attachment_env = binding
            .env
            .iter()
            .map(|(key, value)| (key.clone(), AttachmentConfig::Code(value.clone())))
            .collect();
        let build_arg_names = binding
            .env
            .iter()
            .filter(|(_, value)| value.build_arg)
            .map(|(key, _)| key.clone())
            .collect();

        bindings.push(ResolvedBinding {
            wire: StackBinding {
                name: name.clone(),
                member: Some(binding.member.clone()),
                kind: BindingKind::Code,
                mode,
                mode_source,
                url,
                health,
                namespace: None,
                guard: None,
                publishes: BTreeMap::new(),
                image_digest: None,
            },
            role: Some(binding.role),
            consumes: binding.consumes.clone(),
            local_exec_complete: binding.local.as_ref().is_some_and(|local| {
                !local.exec.is_empty() && local.exec.iter().all(|part| !part.trim().is_empty())
            }),
            state_local: None,
            publish_templates: binding.publishes.clone(),
            attachment_env,
            build_arg_names,
            off_tier_override: None,
        });
    }

    for (name, binding) in &manifest.state {
        let manifest_mode = workspace_mode_to_wire(binding.default_mode);
        let (mode, mode_source) = selected_mode(name, manifest_mode, selections);
        validate_mode_for_kind(name, BindingKind::State, mode)?;
        let attachment_env = binding
            .env
            .iter()
            .map(|(key, value)| (key.clone(), AttachmentConfig::State(value.clone())))
            .collect();

        bindings.push(ResolvedBinding {
            wire: StackBinding {
                name: name.clone(),
                member: None,
                kind: BindingKind::State,
                mode,
                mode_source,
                url: None,
                health: None,
                namespace: binding.namespace_env.as_ref().map(|_| namespace.clone()),
                guard: None,
                publishes: BTreeMap::new(),
                image_digest: None,
            },
            role: None,
            consumes: binding.consumes.clone(),
            local_exec_complete: false,
            state_local: binding.local.clone(),
            publish_templates: BTreeMap::new(),
            attachment_env,
            build_arg_names: BTreeSet::new(),
            off_tier_override: binding
                .off
                .as_ref()
                .and_then(|config| config.tier_override.clone()),
        });
    }

    bindings.sort_by(|left, right| left.wire.name.cmp(&right.wire.name));
    let mut table = BindingTable {
        workspace: manifest.workspace.name.clone(),
        environment: environment.to_owned(),
        bindings,
        isolation,
        reachability: StateReachability::default(),
        guard_outcomes: Vec::new(),
        overridden_guards: Vec::new(),
        hosted_runtime: None,
        hosted_runtime_observed: None,
    };
    table.reachability = compute_state_reachability(&table)?;
    Ok(table)
}

fn finish_mode_resolution(
    manifest: &WorkspaceConfig,
    mut table: BindingTable,
    selections: &ModeSelections,
    confirmed: bool,
) -> Result<BindingTable> {
    apply_guards(&mut table, selections, confirmed)?;
    table.reachability = compute_state_reachability(&table)?;
    let namespace = table.isolation.namespace.clone();
    table.isolation.namespace_env = manifest
        .state
        .iter()
        .filter(|(name, _)| table.reachability.contains(name))
        .filter_map(|(_, binding)| binding.namespace_env.as_ref())
        .map(|name| (name.clone(), namespace.clone()))
        .collect();
    Ok(table)
}

#[cfg(test)]
#[derive(Default)]
struct ResolutionActivityCounters {
    guards: usize,
    secrets: usize,
    runtime: usize,
}

#[cfg(test)]
fn resolve_modes_with_activity_counters(
    manifest: &WorkspaceConfig,
    environment: &str,
    selections: &ModeSelections,
    confirmed: bool,
    activity: &mut ResolutionActivityCounters,
) -> Result<BindingTable> {
    let table = resolve_selected_modes(manifest, environment, selections)?;
    activity.guards += 1;
    let table = finish_mode_resolution(manifest, table, selections, confirmed)?;
    // These counters stand in for the first downstream boundaries. They are
    // incremented only after topology and guards have both succeeded.
    activity.secrets += 1;
    activity.runtime += 1;
    Ok(table)
}

fn compute_state_reachability(table: &BindingTable) -> Result<StateReachability> {
    let bindings = table
        .bindings
        .iter()
        .map(|binding| (binding.wire.name.as_str(), binding))
        .collect::<BTreeMap<_, _>>();

    for binding in &table.bindings {
        for consumed in &binding.consumes {
            if consumed == &binding.wire.name {
                return Err(StackErrorCode::BindingCycleDetected.error(format!(
                    "workspace binding `{}` consumes itself",
                    binding.wire.name
                )));
            }
            if !bindings.contains_key(consumed.as_str()) {
                return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                    "workspace binding `{}` consumes unknown binding `{consumed}`",
                    binding.wire.name
                )));
            }
        }
    }

    let mut states = BTreeMap::<&str, u8>::new();
    let mut path = Vec::<&str>::new();
    for name in bindings.keys().copied() {
        visit_consumes(name, &bindings, &mut states, &mut path)?;
    }

    let roots = table
        .bindings
        .iter()
        .filter(|binding| {
            binding.wire.kind == BindingKind::Code && is_local_workload(binding.wire.mode)
        })
        .map(|binding| binding.wire.name.clone())
        .collect::<BTreeSet<_>>();
    for root in &roots {
        let binding = bindings
            .get(root.as_str())
            .expect("local root is present in binding index");
        if binding.wire.mode == BindingMode::Local && !binding.local_exec_complete {
            return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "reachable local code binding `{root}` requires a non-empty local exec recipe"
            )));
        }
    }

    let mut reachable = StateReachability::default();
    let mut pending = roots;
    while let Some(name) = pending.pop_first() {
        if !reachable.nodes.insert(name.clone()) {
            continue;
        }
        let binding = bindings
            .get(name.as_str())
            .expect("reachable binding is present in binding index");
        if binding.wire.kind == BindingKind::State && binding.wire.mode == BindingMode::Local {
            validate_local_state_recipe(binding)?;
            reachable.local_states.insert(name.clone());
        }
        for consumed in &binding.consumes {
            let target = bindings
                .get(consumed.as_str())
                .expect("consumes targets were validated above");
            if target.wire.mode == BindingMode::Local {
                pending.insert(consumed.clone());
            } else {
                reachable.nodes.insert(consumed.clone());
            }
        }
    }
    // Refuse an unsatisfiable container environment here rather than at start,
    // so `stack plan` and `--dry-run` report it without touching Docker.
    local_state_compose_environment(reachable.local_states.iter().map(|name| {
        *bindings
            .get(name.as_str())
            .expect("reachable local state is present in binding index")
    }))?;
    Ok(reachable)
}

fn validate_local_state_recipe(binding: &ResolvedBinding) -> Result<()> {
    let invalid = binding.state_local.as_ref().is_none_or(|local| {
        local
            .image
            .as_deref()
            .is_none_or(|image| image.trim().is_empty())
            || local.host_port.is_none_or(|port| port == 0)
            || local.container_port.is_none_or(|port| port == 0)
            || local.command.is_empty()
            || local.command.iter().any(|part| part.trim().is_empty())
    });
    if invalid {
        return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
            "reachable local state binding `{}` requires a non-empty image, non-zero host_port and container_port, and a non-empty command",
            binding.wire.name
        )));
    }
    let local = binding
        .state_local
        .as_ref()
        .expect("a complete local recipe was just validated");
    for (name, value) in &local.environment {
        if !valid_environment_name(name) {
            // The offending text stays out of the message: a `KEY=value` name
            // would put the value in the error and in every log that carries it.
            return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "local state binding `{}` declares a container input that is not a bare environment-variable name",
                binding.wire.name
            )));
        }
        if is_container_runtime_control_name(name) {
            // These never reach the container. `docker compose` reads its own
            // configuration from the environment it is given, and the ownership
            // and cleanup commands do not receive this map — so a manifest
            // `DOCKER_HOST` would create containers on one daemon while
            // `docker container ls`/`rm` inspected and cleaned another, and the
            // orphans left behind would be reported as a complete cleanup.
            return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "local state binding `{}` declares container input `{name}`, which configures the container runtime client rather than the container",
                binding.wire.name
            )));
        }
        if value.trim().is_empty() {
            return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "local state binding `{}` declares container input `{name}` with an empty value",
                binding.wire.name
            )));
        }
    }
    if let Some(healthcheck) = &local.healthcheck {
        healthcheck.validate(&binding.wire.name)?;
    }
    Ok(())
}

/// Merge every reachable local state's container inputs into the single
/// process environment Compose is invoked with.
///
/// Compose resolves a bare name in the generated file from its own process
/// environment, and that environment is shared by the whole project. Two
/// services asking for one name with different values cannot both be honoured,
/// so the disagreement is a manifest error rather than a silent last writer.
fn local_state_compose_environment<'a>(
    locals: impl IntoIterator<Item = &'a ResolvedBinding>,
) -> Result<BTreeMap<String, String>> {
    let mut merged = BTreeMap::<String, (&str, &str)>::new();
    for binding in locals {
        let Some(local) = binding.state_local.as_ref() else {
            continue;
        };
        for (name, value) in &local.environment {
            if let Some((owner, existing)) = merged.get(name)
                && existing != value
            {
                return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                    "local state bindings `{owner}` and `{}` declare different values for container input `{name}`",
                    binding.wire.name
                )));
            }
            merged.insert(name.clone(), (&binding.wire.name, value));
        }
    }
    Ok(merged
        .into_iter()
        .map(|(name, (_, value))| (name, value.to_owned()))
        .collect())
}

/// Stamp the reserved hosted runtime and force in-sandbox code to local.
fn apply_hosted_runtime_to_table(
    manifest: &WorkspaceConfig,
    table: &mut BindingTable,
    hosted_runtime: Option<RuntimeSelector>,
) {
    table.hosted_runtime = hosted_runtime;
    if hosted_runtime != Some(RuntimeSelector::Modal) {
        return;
    }
    for binding in &mut table.bindings {
        if binding.wire.kind != BindingKind::Code || binding.wire.mode == BindingMode::Off {
            continue;
        }
        let requested_mode = binding.wire.mode;
        let (url, health) = manifest
            .bindings
            .get(&binding.wire.name)
            .and_then(|config| config.local.as_ref())
            .map_or((None, None), |recipe| {
                (recipe.url.clone(), recipe.health.clone())
            });
        binding.wire.mode = BindingMode::Local;
        binding.wire.mode_source = ModeSource::Guard;
        binding.wire.url = url;
        binding.wire.health = health;
        binding.wire.guard = Some(GuardApplication {
            code: GuardCode::HostedModalForcesLocalCode,
            forced_mode: BindingMode::Local,
            requested_mode: Some(requested_mode),
            reason: HOSTED_MODAL_COMPUTE_WARNING.to_owned(),
            override_command: None,
        });
    }
    table.guard_outcomes.push(GuardOutcome {
        guard: GuardCode::HostedModalForcesLocalCode,
        forced_mode: Some(BindingMode::Local),
        reason: HOSTED_MODAL_COMPUTE_WARNING.to_owned(),
        severity: GuardSeverity::Warn,
    });
}

fn apply_guards(
    table: &mut BindingTable,
    selections: &ModeSelections,
    confirmed: bool,
) -> Result<()> {
    let local_queue_consumers = table
        .bindings
        .iter()
        .filter(|binding| {
            binding.role == Some(BindingRole::QueueConsumer) && is_local_workload(binding.wire.mode)
        })
        .map(|binding| (binding.wire.name.clone(), binding.consumes.clone()))
        .collect::<Vec<_>>();

    let local_temporal_consumers = local_queue_consumers
        .iter()
        .filter(|(_, consumes)| consumes.iter().any(|name| name == "temporal"))
        .collect::<Vec<_>>();
    if !local_temporal_consumers.is_empty() {
        let consumers = local_temporal_consumers
            .iter()
            .map(|(name, _)| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        apply_forcing_guard(
            table,
            selections,
            confirmed,
            "temporal",
            GuardCode::SharedTemporalRefused,
            BindingMode::Local,
            format!(
                "local queue consumer(s) {consumers} require `temporal` to be `local` to avoid polling shared preprod task queues"
            ),
        )?;
        table.reachability = compute_state_reachability(table)?;
    }

    let shared_migration_bindings = table
        .bindings
        .iter()
        .filter(|binding| {
            binding.wire.kind == BindingKind::State
                && table.reachability.contains(&binding.wire.name)
                && binding.wire.mode == BindingMode::Shared
                && binding.attachment_env.values().any(|config| {
                    matches!(
                        config,
                        AttachmentConfig::State(StateEnvBinding::Detailed(details))
                            if details.refuse_when_shared
                    )
                })
        })
        .map(|binding| binding.wire.name.clone())
        .collect::<Vec<_>>();
    for name in shared_migration_bindings {
        table.guard_outcomes.push(GuardOutcome {
            guard: GuardCode::MigrationAgainstSharedDataRefused,
            forced_mode: None,
            reason: format!(
                "`{name}` is `shared`, so migration-only environment variables are withheld and migration-shaped commands must be refused"
            ),
            severity: GuardSeverity::Force,
        });
    }

    if table.bindings.iter().any(|binding| {
        binding.wire.name == "redis"
            && table.reachability.contains("redis")
            && binding.wire.mode == BindingMode::Shared
    }) {
        apply_forcing_guard(
            table,
            selections,
            confirmed,
            "redis",
            GuardCode::RedisNeverShared,
            BindingMode::Local,
            "`redis` must be `local` because shared preprod Redis is passwordless and inaccessible outside its private network".to_owned(),
        )?;
        table.reachability = compute_state_reachability(table)?;
    }

    let local_nats_consumers = local_queue_consumers
        .iter()
        .filter(|(_, consumes)| consumes.iter().any(|name| name == "nats"))
        .map(|(name, _)| format!("`{name}`"))
        .collect::<Vec<_>>();
    if !local_nats_consumers.is_empty() {
        apply_forcing_guard(
            table,
            selections,
            confirmed,
            "nats",
            GuardCode::NatsRequiredForOutbox,
            BindingMode::Local,
            format!(
                "local queue consumer(s) {} consume `nats`, so `nats` is required in `local` mode",
                local_nats_consumers.join(", ")
            ),
        )?;
    }

    let local_code_bindings = table
        .bindings
        .iter()
        .filter(|binding| {
            binding.wire.kind == BindingKind::Code && is_local_workload(binding.wire.mode)
        })
        .map(|binding| binding.wire.name.clone())
        .collect::<BTreeSet<_>>();
    let shared_consumers = table
        .bindings
        .iter()
        .filter(|binding| {
            binding.role == Some(BindingRole::Http)
                && table.reachability.contains(&binding.wire.name)
                && binding.wire.mode == BindingMode::Shared
                && binding
                    .consumes
                    .iter()
                    .any(|name| local_code_bindings.contains(name))
        })
        .map(|binding| {
            let local_dependencies = binding
                .consumes
                .iter()
                .filter(|name| local_code_bindings.contains(*name))
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            (binding.wire.name.clone(), local_dependencies)
        })
        .collect::<Vec<_>>();
    for (consumer, dependencies) in shared_consumers {
        table.guard_outcomes.push(GuardOutcome {
            guard: GuardCode::SharedFrontendIsShared,
            forced_mode: None,
            reason: format!(
                "shared HTTP binding `{consumer}` consumes local binding(s) {dependencies}; add `--local {consumer}` because shared deployments cannot be repointed per sandbox"
            ),
            severity: GuardSeverity::Warn,
        });
    }

    Ok(())
}

fn apply_forcing_guard(
    table: &mut BindingTable,
    selections: &ModeSelections,
    confirmed: bool,
    binding_name: &str,
    guard: GuardCode,
    forced_mode: BindingMode,
    reason: String,
) -> Result<()> {
    let Some(index) = table
        .bindings
        .iter()
        .position(|binding| binding.wire.name == binding_name)
    else {
        return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
            "guard `{}` requires `{binding_name}` to be declared in {}, but the active guard target is missing: {reason}",
            guard.as_str(),
            workspace::WORKSPACE_FILE_NAME,
        )));
    };
    let requested_mode = table.bindings[index].wire.mode;
    if requested_mode == forced_mode {
        validate_forced_local_target(&table.bindings[index], binding_name, guard)?;
        return Ok(());
    }

    let outcome = GuardOutcome {
        guard,
        forced_mode: Some(forced_mode),
        reason: reason.clone(),
        severity: GuardSeverity::Force,
    };
    let explicitly_shared = selections.flags.get(binding_name) == Some(&BindingMode::Shared);
    if explicitly_shared {
        if !confirmed {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "confirmation_required",
                format!(
                    "guard `{}` refuses `--shared {binding_name}` without explicit confirmation: {reason}",
                    guard.as_str()
                ),
            )
            .with_suggestion(format!(
                "Review the risk, then re-run with `--shared {binding_name} --yes` to override this guard."
            )));
        }
        table.overridden_guards.push(outcome);
        return Ok(());
    }

    if matches!(
        table.bindings[index].wire.mode_source,
        ModeSource::Flag | ModeSource::Env
    ) {
        return Ok(());
    }

    validate_forced_local_target(&table.bindings[index], binding_name, guard)?;

    table.bindings[index].wire.mode = forced_mode;
    table.bindings[index].wire.mode_source = ModeSource::Guard;
    table.bindings[index].wire.guard = Some(GuardApplication {
        code: guard,
        forced_mode,
        requested_mode: Some(requested_mode),
        reason,
        override_command: Some(format!("repobox stack up --shared {binding_name} --yes")),
    });
    table.guard_outcomes.push(outcome);
    Ok(())
}

fn validate_forced_local_target(
    binding: &ResolvedBinding,
    binding_name: &str,
    guard: GuardCode,
) -> Result<()> {
    if binding.wire.kind == BindingKind::State {
        return validate_local_state_recipe(binding);
    }

    Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
        "guard `{}` cannot force `{binding_name}` to `local`: the target must be a state binding with a complete local container recipe in {}",
        guard.as_str(),
        workspace::WORKSPACE_FILE_NAME,
    )))
}

fn validate_selection_names(manifest: &WorkspaceConfig, selections: &ModeSelections) -> Result<()> {
    for name in selections.flags.keys().chain(selections.env.keys()) {
        if !manifest.bindings.contains_key(name) && !manifest.state.contains_key(name) {
            return Err(StackErrorCode::UnknownBinding.error(format!(
                "binding `{name}` is not declared in {}",
                workspace::WORKSPACE_FILE_NAME
            )));
        }
    }
    Ok(())
}

fn selected_mode(
    name: &str,
    manifest_default: BindingMode,
    selections: &ModeSelections,
) -> (BindingMode, ModeSource) {
    if let Some(mode) = selections.flags.get(name) {
        (*mode, ModeSource::Flag)
    } else if let Some(mode) = selections.env.get(name) {
        (*mode, ModeSource::Env)
    } else {
        // P1B-2 applies any guard between the two user-input levels and this
        // manifest fallback, preserving ModeSource::Guard on forced rows.
        (manifest_default, ModeSource::Manifest)
    }
}

fn validate_mode_for_kind(name: &str, kind: BindingKind, mode: BindingMode) -> Result<()> {
    if kind == BindingKind::State && mode == BindingMode::Image {
        return Err(image_mode_illegal_for_state(name));
    }
    let legal = match kind {
        BindingKind::Code => mode != BindingMode::Branch,
        BindingKind::State => mode != BindingMode::Hosted,
    };
    if legal {
        return Ok(());
    }

    let kind_name = match kind {
        BindingKind::Code => "code",
        BindingKind::State => "state",
    };
    Err(StackErrorCode::IllegalModeForKind.error(format!(
        "{kind_name} binding `{name}` cannot use mode `{}`",
        mode_name(mode)
    )))
}

const fn workspace_mode_to_wire(mode: workspace::BindingMode) -> BindingMode {
    match mode {
        workspace::BindingMode::Shared => BindingMode::Shared,
        workspace::BindingMode::Local => BindingMode::Local,
        workspace::BindingMode::Branch => BindingMode::Branch,
        workspace::BindingMode::Hosted => BindingMode::Hosted,
        workspace::BindingMode::Off => BindingMode::Off,
    }
}

/// Expand the committed, non-secret attachment descriptors for active bindings.
///
/// Provider-backed state values and fetched secret-bundle values intentionally
/// remain unresolved here. This package only contributes literal manifest
/// values, expanded templates, build-argument markers, and generated-secret
/// descriptors.
fn expand_templates(table: &BindingTable) -> Result<AttachmentPlan> {
    validate_consumes_acyclic(table)?;

    let bindings_by_name = table
        .bindings
        .iter()
        .map(|binding| (binding.wire.name.as_str(), binding))
        .collect::<BTreeMap<_, _>>();
    let mut values = BTreeMap::new();
    let mut templates = BTreeMap::new();
    let mut build_arg_names = BTreeSet::new();
    let mut generated = BTreeMap::new();
    let mut claimed_names = BTreeMap::<String, String>::new();

    for binding in table.bindings.iter().filter(|binding| {
        binding.wire.mode != BindingMode::Off
            && (binding.wire.kind != BindingKind::State
                || table.reachability.contains(&binding.wire.name))
    }) {
        let source = format!("binding `{}`", binding.wire.name);

        for (name, template) in &binding.publish_templates {
            claim_attachment_name(&mut claimed_names, name, &format!("{source} publishes"))?;
            let expanded = expand_template_value(
                template,
                binding,
                &bindings_by_name,
                &table.isolation.namespace,
                name,
            )?;
            insert_expanded_value(&mut values, &mut templates, name, expanded);
        }

        for (name, config) in &binding.attachment_env {
            claim_attachment_name(&mut claimed_names, name, &format!("{source} env"))?;
            if binding.build_arg_names.contains(name) {
                build_arg_names.insert(name.clone());
            }

            match config {
                AttachmentConfig::Code(config) => {
                    if let Some(value) = &config.value {
                        let expanded = expand_template_value(
                            value,
                            binding,
                            &bindings_by_name,
                            &table.isolation.namespace,
                            name,
                        )?;
                        insert_expanded_value(&mut values, &mut templates, name, expanded);
                    } else if let Some(descriptor) = &config.generated {
                        generated.insert(name.clone(), descriptor.clone());
                    }
                }
                // These describe how a provider result will be attached; they
                // are not literal values and resolving them belongs to the
                // provider/environment packages.
                AttachmentConfig::State(_) => {}
            }
        }
    }

    Ok(AttachmentPlan {
        values,
        templates,
        build_arg_names,
        generated,
    })
}

/// Merge the base bundle, unconditional namespace isolation, and resolved
/// attachments into the exact environment passed to local processes.
///
/// `tooling_bundle` is deliberately separate from `base_bundle`: tooling
/// credentials are provenance-bearing inputs, never wholesale child env.
fn resolve_stack_environment(
    manifest: &WorkspaceConfig,
    table: &BindingTable,
    attachments: &AttachmentPlan,
    base_bundle: BaseBundleRef<'_>,
    tooling_bundle: &BTreeMap<String, String>,
    app_role_bundle: Option<&BTreeMap<String, String>>,
    cached_master_key: Option<&str>,
) -> Result<StackEnvironment> {
    let workspace_branch_database_url = tooling_bundle
        .get(WORKSPACE_BRANCH_DATABASE_URL)
        .filter(|value| !value.is_empty());
    let shared_postgres = table.bindings.iter().any(|binding| {
        binding.wire.name == "postgres"
            && table.reachability.contains("postgres")
            && binding.wire.mode == BindingMode::Shared
    });
    let direct_database_names = shared_postgres_direct_names(manifest, shared_postgres);

    if shared_postgres
        && table
            .isolation
            .namespace_env
            .keys()
            .any(|name| name == "DATABASE_URL" || direct_database_names.contains(name))
    {
        return Err(StackErrorCode::SharedDatabaseCredentialUnproven
            .error("shared postgres namespace_env collides with a protected database credential"));
    }

    if shared_postgres
        && (base_bundle.variables.contains_key("DATABASE_URL")
            || attachments.values.contains_key("DATABASE_URL")
            || attachments.templates.contains_key("DATABASE_URL")
            || attachments.generated.contains_key("DATABASE_URL")
            || manifest.secrets.overrides.contains_key("DATABASE_URL")
            || manifest
                .secrets
                .generated_stable
                .iter()
                .any(|name| name == "DATABASE_URL"))
    {
        return Err(StackErrorCode::SharedDatabaseCredentialUnproven.error(
            "shared postgres received a competing DATABASE_URL outside the provisioned tooling credential",
        ));
    }
    if shared_postgres && app_role_bundle.is_some_and(|bundle| bundle.contains_key("DATABASE_URL"))
    {
        return Err(StackErrorCode::SharedDatabaseCredentialUnproven
            .error("shared postgres app-role bundle contained a competing DATABASE_URL source"));
    }

    let mut variables = BTreeMap::new();
    let mut layers = BTreeMap::new();
    let mut redactor = SecretRedactor::default();
    for (name, value) in base_bundle.variables {
        if direct_database_names.contains(name) {
            continue;
        }
        insert_environment_value(&mut variables, &mut layers, name, value, LAYER_BASE);
        redactor.add(value);
    }

    if shared_postgres {
        let (credential, required_key, source) = if let Some(app_role_bundle) = app_role_bundle {
            (
                app_role_bundle.get(TOOLING_APP_ROLE_DATABASE_URL),
                TOOLING_APP_ROLE_DATABASE_URL,
                TOOLING_APP_ROLE_DESCRIPTOR,
            )
        } else {
            (
                tooling_bundle.get(TOOLING_READ_ONLY_DATABASE_URL),
                TOOLING_READ_ONLY_DATABASE_URL,
                "preprod:/repobox:XATA_PREPROD_RO_URL",
            )
        };
        let database_url = credential
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                StackErrorCode::SharedDatabaseCredentialUnproven.error(format!(
                    "shared postgres requires non-empty {required_key} from {source}"
                ))
            })?;
        insert_environment_value(
            &mut variables,
            &mut layers,
            "DATABASE_URL",
            database_url,
            LAYER_BASE,
        );
        redactor.add(database_url);
    }

    for (name, value) in &table.isolation.namespace_env {
        insert_environment_value(&mut variables, &mut layers, name, value, LAYER_ISOLATION);
    }

    apply_state_attachment_values(
        manifest,
        table,
        &mut variables,
        &mut layers,
        shared_postgres,
        workspace_branch_database_url.map(String::as_str),
    )?;

    for (name, value) in attachments.values.iter().chain(&attachments.templates) {
        if direct_database_names.contains(name) {
            continue;
        }
        insert_environment_value(&mut variables, &mut layers, name, value, LAYER_ATTACHMENT);
    }

    let generated_names = attachments
        .generated
        .keys()
        .chain(&manifest.secrets.generated_stable)
        .cloned()
        .collect::<BTreeSet<_>>();
    if generated_names
        .iter()
        .any(|name| manifest.secrets.overrides.contains_key(name))
    {
        return Err(StackErrorCode::WorkspaceManifestInvalid
            .error("a generated stable secret cannot also be declared in secrets.overrides"));
    }
    for (name, descriptor) in &attachments.generated {
        if !descriptor.stable_per_environment || descriptor.bytes != 32 {
            return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "generated env `{name}` must request a stable 32-byte secret"
            )));
        }
    }

    if !generated_names.is_empty() {
        let master_key = tooling_bundle
            .get(WORKSPACE_MASTER_KEY)
            .filter(|value| !value.is_empty())
            .map(String::as_str)
            .or(cached_master_key)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                RepoboxError::new(
                    ErrorKind::Usage,
                    "workspace_master_key_missing",
                    "REPOBOX_WORKSPACE_MASTER_KEY is absent from preprod:/repobox and the local cache",
                )
                .with_suggestion(
                    "Run `infisical run --env=preprod --path=/repobox -- repobox stack up --no-input` so the machine identity can supply the workspace master key.",
                )
            })?;
        for name in generated_names {
            if direct_database_names.contains(&name) {
                continue;
            }
            let value = derive_stable_secret(
                master_key.as_bytes(),
                manifest.workspace.id,
                &table.environment,
                &name,
            );
            insert_environment_value(&mut variables, &mut layers, &name, &value, LAYER_ATTACHMENT);
            redactor.add(&value);
        }
    }

    for (name, template) in &manifest.secrets.overrides {
        if direct_database_names.contains(name) {
            continue;
        }
        let value = template.replace("{namespace}", &table.isolation.namespace);
        insert_environment_value(&mut variables, &mut layers, name, &value, LAYER_ATTACHMENT);
        redactor.add(&value);
    }

    let build_args = attachments
        .build_arg_names
        .iter()
        .filter_map(|name| {
            variables
                .get(name)
                .map(|value| (name.clone(), value.clone()))
        })
        .collect();
    reject_wrapper_control_before_launch(&variables)?;
    // Register the divergent copies before they can reach a child process: the
    // redactor is built from the shared bundle only, and these values are by
    // definition not in it.  Registration is unconditional even when the copy is
    // not handed to anyone, because it was still materialized from the store.
    //
    // Re-routing is not.  Divergence says which of two *bundle* copies a member
    // reads, so it only applies where the bundle actually won: a name the
    // isolation, attachment, generated or manifest-override layers resolved
    // outranks it, and swapping there would demote a higher-precedence value to
    // a bundle one.  A name dropped from `variables` upstream (a withheld
    // direct-database credential, say) is likewise never reinstated.
    let mut member_overrides: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (name, (member, value)) in base_bundle.divergent.into_iter().flatten() {
        redactor.add(value);
        if layers.get(name.as_str()) != Some(&LAYER_BASE) {
            continue;
        }
        member_overrides
            .entry(member.clone())
            .or_default()
            .insert(name.clone(), value.clone());
    }
    Ok(StackEnvironment {
        variables,
        build_args,
        redactor,
        layers,
        member_overrides,
        base_sources: base_bundle.sources.cloned().unwrap_or_default(),
    })
}

fn reject_wrapper_control_before_launch(variables: &BTreeMap<String, String>) -> Result<()> {
    if variables.contains_key(INFISICAL_WRAPPER_PASSPHRASE) {
        return Err(StackErrorCode::SecretBundleFailed.error(
            "a reserved secret-source control variable reached the pre-launch environment",
        ));
    }
    Ok(())
}

fn insert_environment_value(
    variables: &mut BTreeMap<String, String>,
    layers: &mut BTreeMap<String, &'static str>,
    name: &str,
    value: &str,
    layer: &'static str,
) {
    variables.insert(name.to_owned(), value.to_owned());
    layers.insert(name.to_owned(), layer);
}

fn shared_postgres_direct_names(
    manifest: &WorkspaceConfig,
    shared_postgres: bool,
) -> BTreeSet<String> {
    if !shared_postgres {
        return BTreeSet::new();
    }
    manifest
        .state
        .get("postgres")
        .into_iter()
        .flat_map(|binding| &binding.env)
        .filter(|(_, attachment)| match attachment {
            StateEnvBinding::Shorthand(kind) => kind == "direct",
            StateEnvBinding::Detailed(details) => details.direct || details.refuse_when_shared,
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn planned_stack_environment(
    manifest: &WorkspaceConfig,
    table: &BindingTable,
    attachments: &AttachmentPlan,
    write_escalation: bool,
) -> Result<Vec<EnvAssignment>> {
    let shared_postgres = table.bindings.iter().any(|binding| {
        binding.wire.name == "postgres"
            && table.reachability.contains("postgres")
            && binding.wire.mode == BindingMode::Shared
    });
    let direct_names = shared_postgres_direct_names(manifest, shared_postgres);
    if shared_postgres
        && table
            .isolation
            .namespace_env
            .keys()
            .any(|name| name == "DATABASE_URL" || direct_names.contains(name))
    {
        return Err(StackErrorCode::SharedDatabaseCredentialUnproven
            .error("shared postgres namespace_env collides with a protected database credential"));
    }
    let mut assignments = BTreeMap::<String, EnvAssignment>::new();
    if shared_postgres {
        assignments.insert(
            "DATABASE_URL".to_owned(),
            EnvAssignment {
                name: "DATABASE_URL".to_owned(),
                layer: EnvLayer::Base,
                source: if write_escalation {
                    TOOLING_APP_ROLE_DESCRIPTOR.to_owned()
                } else {
                    format!("preprod:/repobox:{TOOLING_READ_ONLY_DATABASE_URL}")
                },
                build_arg: false,
                secret: true,
            },
        );
    }

    for name in table.isolation.namespace_env.keys() {
        assignments.insert(
            name.clone(),
            EnvAssignment {
                name: name.clone(),
                layer: EnvLayer::Isolation,
                source: "namespace_env".to_owned(),
                build_arg: attachments.build_arg_names.contains(name),
                secret: false,
            },
        );
    }
    for resolved in table.bindings.iter().filter(|binding| {
        binding.wire.kind == BindingKind::State && table.reachability.contains(&binding.wire.name)
    }) {
        if resolved.wire.mode == BindingMode::Off {
            continue;
        }
        let config = manifest
            .state
            .get(&resolved.wire.name)
            .expect("resolved state binding came from the manifest");
        for name in config.env.keys() {
            if direct_names.contains(name)
                || (shared_postgres && resolved.wire.name == "postgres" && name == "DATABASE_URL")
            {
                continue;
            }
            assignments.insert(
                name.clone(),
                EnvAssignment {
                    name: name.clone(),
                    layer: EnvLayer::Attachment,
                    source: format!("state:{}", resolved.wire.name),
                    build_arg: attachments.build_arg_names.contains(name),
                    secret: matches!(
                        resolved.wire.mode,
                        BindingMode::Shared | BindingMode::Branch
                    ),
                },
            );
        }
    }
    for name in attachments
        .values
        .keys()
        .chain(attachments.templates.keys())
        .chain(attachments.generated.keys())
        .chain(manifest.secrets.generated_stable.iter())
        .chain(manifest.secrets.overrides.keys())
    {
        if direct_names.contains(name) {
            continue;
        }
        let generated = attachments.generated.contains_key(name)
            || manifest
                .secrets
                .generated_stable
                .iter()
                .any(|generated| generated == name);
        let manifest_override = manifest.secrets.overrides.contains_key(name);
        assignments.insert(
            name.clone(),
            EnvAssignment {
                name: name.clone(),
                layer: EnvLayer::Attachment,
                source: if generated {
                    "generated_stable".to_owned()
                } else if manifest_override {
                    "manifest_override".to_owned()
                } else {
                    "attachment".to_owned()
                },
                build_arg: attachments.build_arg_names.contains(name),
                secret: generated || manifest_override,
            },
        );
    }
    Ok(assignments.into_values().collect())
}

fn planned_secret_sources(manifest: &WorkspaceConfig) -> Vec<PlannedSecretSource> {
    match manifest.secrets.source {
        SecretSource::Infisical => manifest
            .secrets
            .paths
            .backend
            .descriptors()
            .iter()
            .map(|descriptor| PlannedSecretSource {
                source: format!("infisical:{}", descriptor.path),
                required_keys: descriptor.required_keys.clone(),
                allow_overrides: descriptor.allow_overrides.clone(),
            })
            .collect(),
        SecretSource::Railway => vec![PlannedSecretSource {
            source: "railway:api".to_owned(),
            required_keys: Vec::new(),
            allow_overrides: Vec::new(),
        }],
    }
}

fn apply_state_attachment_values(
    manifest: &WorkspaceConfig,
    table: &BindingTable,
    variables: &mut BTreeMap<String, String>,
    layers: &mut BTreeMap<String, &'static str>,
    shared_postgres: bool,
    workspace_branch_database_url: Option<&str>,
) -> Result<()> {
    for resolved in table.bindings.iter().filter(|binding| {
        binding.wire.kind == BindingKind::State && table.reachability.contains(&binding.wire.name)
    }) {
        let config = manifest
            .state
            .get(&resolved.wire.name)
            .expect("resolved state binding came from the manifest");
        for name in config.env.keys() {
            if shared_postgres && resolved.wire.name == "postgres" && name == "DATABASE_URL" {
                continue;
            }
            match resolved.wire.mode {
                BindingMode::Shared => {
                    // L1 already carries the shared service's application
                    // value. Marking it as attachment records the winning
                    // per-mode decision without changing its secret value.
                    if variables.contains_key(name) {
                        layers.insert(name.clone(), LAYER_ATTACHMENT);
                    }
                }
                BindingMode::Local => {
                    let local = config.local.as_ref().ok_or_else(|| {
                        StackErrorCode::WorkspaceManifestInvalid.error(format!(
                            "local state binding `{}` has no local recipe",
                            resolved.wire.name
                        ))
                    })?;
                    let descriptor = &config.env[name];
                    let host_port = local.host_port.ok_or_else(|| {
                        StackErrorCode::WorkspaceManifestInvalid.error(format!(
                            "reachable local state binding `{}` has no host_port",
                            resolved.wire.name
                        ))
                    })?;
                    let value =
                        local_state_attachment_value(&resolved.wire.name, host_port, descriptor)?;
                    insert_environment_value(variables, layers, name, &value, LAYER_ATTACHMENT);
                }
                BindingMode::Off => {
                    variables.remove(name);
                    layers.remove(name);
                }
                BindingMode::Branch => {
                    let url = workspace_branch_database_url.ok_or_else(|| {
                        StackErrorCode::ProviderOperationUnsupported.error(format!(
                            "branch credentials for state binding `{}` have not been materialized",
                            resolved.wire.name
                        ))
                    })?;
                    insert_environment_value(variables, layers, name, url, LAYER_ATTACHMENT);
                }
                BindingMode::Hosted | BindingMode::Image => {
                    unreachable!("hosted and image modes are illegal for state bindings")
                }
            }
        }
    }
    Ok(())
}

fn local_state_attachment_value(
    binding_name: &str,
    port: u16,
    descriptor: &StateEnvBinding,
) -> Result<String> {
    let kind = match descriptor {
        StateEnvBinding::Shorthand(kind) => kind.as_str(),
        StateEnvBinding::Detailed(details) if details.direct => "direct",
        StateEnvBinding::Detailed(_) => "url",
    };
    let value = match kind {
        "clear_when_local" => String::new(),
        "hostport" => format!("127.0.0.1:{port}"),
        "endpoint" => format!("http://127.0.0.1:{port}"),
        "url" => match binding_name {
            "redis" => format!("redis://127.0.0.1:{port}"),
            "nats" => format!("nats://127.0.0.1:{port}"),
            _ => format!("http://127.0.0.1:{port}"),
        },
        "pooled" | "direct" if binding_name == "postgres" => {
            format!("postgresql://postgres@127.0.0.1:{port}/postgres")
        }
        other => {
            return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "local state binding `{binding_name}` uses unsupported env attachment `{other}`"
            )));
        }
    };
    Ok(value)
}

/// Plan the generated service config without reading or writing its contents.
///
/// This is the dry-run seam: callers can report the target path and rewrite
/// names while the manifest-provided rewrite values remain private.
fn plan_service_config(
    table: &BindingTable,
    source_path: &Path,
    state_root: &Path,
    target_dir: &Path,
) -> Result<GeneratedServiceConfigPlan> {
    let rewrites = collect_service_config_rewrites(table)?;
    let target_path = target_dir.join(SERVICE_CONFIG_OUTPUT_FILE);
    validate_service_config_paths(source_path, state_root, &target_path)?;
    Ok(GeneratedServiceConfigPlan {
        target_path,
        rewrite_names: rewrites.into_keys().collect(),
    })
}

/// Copy the committed service config into state and apply mode-driven rewrites.
fn generate_service_config(
    table: &BindingTable,
    source_path: &Path,
    state_root: &Path,
    target_dir: &Path,
) -> Result<GeneratedServiceConfigPlan> {
    let rewrites = collect_service_config_rewrites(table)?;
    let target_path = target_dir.join(SERVICE_CONFIG_OUTPUT_FILE);
    let validated_state_root =
        validate_service_config_paths(source_path, state_root, &target_path)?;

    let source = fs::read_to_string(source_path).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "service_config_read_failed",
            format!(
                "could not read committed service configuration {}: {error}",
                source_path.display()
            ),
        )
        .with_suggestion(format!(
            "Ensure the member repository contains {SERVICE_CONFIG_SOURCE_FILE}."
        ))
    })?;
    let mut document: serde_yaml_ng::Value = serde_yaml_ng::from_str(&source).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Usage,
            "service_config_invalid",
            format!(
                "committed service configuration {} is invalid YAML: {error}",
                source_path.display()
            ),
        )
        .with_suggestion("Fix the committed deploy configuration, then retry the stack command.")
    })?;
    validate_service_config_root(&document)?;
    for (rewrite, value) in &rewrites {
        apply_service_config_rewrite(&mut document, rewrite, value.clone())?;
    }
    let rendered = serde_yaml_ng::to_string(&document).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "service_config_render_failed",
            format!("could not render generated service configuration: {error}"),
        )
        .with_suggestion("Validate the manifest tier overrides, then retry the stack command.")
    })?;

    write_service_config_private(
        state_root,
        &validated_state_root,
        target_dir,
        &target_path,
        rendered.as_bytes(),
    )?;

    Ok(GeneratedServiceConfigPlan {
        target_path,
        rewrite_names: rewrites.into_keys().collect(),
    })
}

fn validate_service_config_paths(
    source_path: &Path,
    state_root: &Path,
    target_path: &Path,
) -> Result<PathBuf> {
    let invalid = |message: String| {
        RepoboxError::new(
            ErrorKind::Usage,
            "generated_config_inside_repository",
            message,
        )
        .with_suggestion("Use RepoboxPaths::workspace_state as the generated-config target.")
    };
    if !source_path.is_absolute() || !state_root.is_absolute() || !target_path.is_absolute() {
        return Err(invalid(
            "generated service configuration paths must be absolute".to_owned(),
        ));
    }
    if !target_path.starts_with(state_root) {
        return Err(invalid(format!(
            "generated service configuration target must stay under the XDG state root {}",
            state_root.display()
        )));
    }

    let resolved_state_root = resolve_with_existing_ancestor(state_root).map_err(|error| {
        invalid(format!(
            "could not resolve XDG state root {}: {error}",
            state_root.display()
        ))
    })?;
    let resolved_target = resolve_with_existing_ancestor(target_path).map_err(|error| {
        invalid(format!(
            "could not resolve generated service configuration target {}: {error}",
            target_path.display()
        ))
    })?;
    if !resolved_target.starts_with(&resolved_state_root) {
        return Err(invalid(format!(
            "generated service configuration target resolves outside the XDG state root {}",
            state_root.display()
        )));
    }

    let source_repository = find_repository_ancestor(source_path).ok_or_else(|| {
        invalid(format!(
            "could not establish the member repository boundary for {}",
            source_path.display()
        ))
    })?;
    let source_repository = fs::canonicalize(source_repository).map_err(|error| {
        invalid(format!(
            "could not resolve the member repository boundary for {}: {error}",
            source_path.display()
        ))
    })?;

    if find_repository_ancestor(target_path).is_some() {
        return Err(invalid(
            "generated service configuration must be written outside every member repository"
                .to_owned(),
        ));
    }

    let existing_target_ancestor = target_path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .ok_or_else(|| {
            invalid("generated service configuration has no existing ancestor".into())
        })?;
    let resolved_target_ancestor = fs::canonicalize(existing_target_ancestor).map_err(|error| {
        invalid(format!(
            "could not resolve generated service configuration target {}: {error}",
            target_path.display()
        ))
    })?;
    if resolved_target_ancestor.starts_with(&source_repository)
        || find_repository_ancestor(&resolved_target_ancestor).is_some()
    {
        return Err(invalid(
            "generated service configuration must be written outside every member repository"
                .to_owned(),
        ));
    }
    Ok(resolved_state_root)
}

fn resolve_with_existing_ancestor(path: &Path) -> std::io::Result<PathBuf> {
    let ancestor = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no existing ancestor"))?;
    let resolved = fs::canonicalize(ancestor)?;
    let suffix = path.strip_prefix(ancestor).map_err(std::io::Error::other)?;
    Ok(resolved.join(suffix))
}

fn find_repository_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|ancestor| ancestor.join(".git").exists())
}

fn validate_service_config_root(document: &serde_yaml_ng::Value) -> Result<()> {
    if document.is_mapping() {
        return Ok(());
    }
    Err(RepoboxError::new(
        ErrorKind::Usage,
        "service_config_invalid",
        "committed service configuration must contain a YAML mapping at its root",
    )
    .with_suggestion("Fix the committed deploy configuration, then retry the stack command."))
}

/// Add the generated config's frozen protocol variable to resolved values.
///
/// `dry_run` deliberately selects planning rather than materialization, so the
/// returned plan is reportable without touching the filesystem.
fn prepare_service_config(
    table: &BindingTable,
    attachments: &mut AttachmentPlan,
    source_path: &Path,
    state_root: &Path,
    target_dir: &Path,
    dry_run: bool,
) -> Result<GeneratedServiceConfigPlan> {
    // Validate every attachment collision and path encoding before the
    // non-dry-run branch can create or replace an artifact. Commit the cloned
    // plan only after generation succeeds so failures remain side-effect free.
    let mut prepared_attachments = attachments.clone();
    let target_path = target_dir.join(SERVICE_CONFIG_OUTPUT_FILE);
    insert_service_config_path(&mut prepared_attachments, &target_path)?;
    let plan = if dry_run {
        plan_service_config(table, source_path, state_root, target_dir)?
    } else {
        generate_service_config(table, source_path, state_root, target_dir)?
    };
    *attachments = prepared_attachments;
    Ok(plan)
}

fn collect_service_config_rewrites(
    table: &BindingTable,
) -> Result<BTreeMap<String, serde_yaml_ng::Value>> {
    let mut rewrites = BTreeMap::new();
    for binding in &table.bindings {
        if binding.wire.kind != BindingKind::State
            || !table.reachability.contains(&binding.wire.name)
            || binding.wire.mode != BindingMode::Off
        {
            continue;
        }
        let Some(tier_override) = &binding.off_tier_override else {
            continue;
        };
        if let Some(storage_tier) = &tier_override.storage {
            let name = "infrastructure.storage.tier".to_owned();
            let value = serde_yaml_ng::Value::String(storage_tier.clone());
            if rewrites
                .insert(name.clone(), value.clone())
                .is_some_and(|previous| previous != value)
            {
                return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
                    "multiple active state bindings declare conflicting `{name}` rewrites"
                )));
            }
        }
    }
    Ok(rewrites)
}

fn apply_service_config_rewrite(
    document: &mut serde_yaml_ng::Value,
    rewrite: &str,
    value: serde_yaml_ng::Value,
) -> Result<()> {
    fn child_mapping<'a>(
        parent: &'a mut serde_yaml_ng::Value,
        segment: &str,
        rewrite: &str,
    ) -> Result<&'a mut serde_yaml_ng::Value> {
        let mapping = parent.as_mapping_mut().ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "service_config_rewrite_invalid",
                format!("cannot apply `{rewrite}` because `{segment}` is not a YAML mapping"),
            )
            .with_suggestion(
                "Fix the committed deploy configuration, then retry the stack command.",
            )
        })?;
        let child = mapping
            .entry(serde_yaml_ng::Value::String(segment.to_owned()))
            .or_insert_with(|| serde_yaml_ng::Value::Mapping(serde_yaml_ng::Mapping::default()));
        if child.as_mapping().is_none() {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "service_config_rewrite_invalid",
                format!("cannot apply `{rewrite}` because `{segment}` is not a YAML mapping"),
            )
            .with_suggestion(
                "Fix the committed deploy configuration, then retry the stack command.",
            ));
        }
        Ok(child)
    }

    if document.as_mapping().is_none() {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "service_config_invalid",
            "committed service configuration must contain a YAML mapping at its root",
        )
        .with_suggestion("Fix the committed deploy configuration, then retry the stack command."));
    }

    let mut current = document;
    let mut segments = rewrite.split('.');
    let leaf = segments
        .next_back()
        .expect("service config rewrite paths contain a key");
    for segment in segments {
        current = child_mapping(current, segment, rewrite)?;
    }
    let mapping = current.as_mapping_mut().ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "service_config_rewrite_invalid",
            format!(
                "cannot apply `{rewrite}` because the parent of `{leaf}` is not a YAML mapping"
            ),
        )
        .with_suggestion("Fix the committed deploy configuration, then retry the stack command.")
    })?;
    mapping.insert(serde_yaml_ng::Value::String(leaf.to_owned()), value);
    Ok(())
}

fn insert_service_config_path(attachments: &mut AttachmentPlan, path: &Path) -> Result<()> {
    if attachments.values.contains_key(SERVICE_CONFIG_ENV)
        || attachments.templates.contains_key(SERVICE_CONFIG_ENV)
        || attachments.generated.contains_key(SERVICE_CONFIG_ENV)
        || attachments.build_arg_names.contains(SERVICE_CONFIG_ENV)
    {
        return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
            "environment variable `{SERVICE_CONFIG_ENV}` conflicts with the generated service-config protocol"
        )));
    }
    let path = path.to_str().ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "service_config_path_invalid",
            "generated service configuration path is not valid UTF-8",
        )
        .with_suggestion("Use a UTF-8-compatible XDG state directory path.")
    })?;
    attachments
        .values
        .insert(SERVICE_CONFIG_ENV.to_owned(), path.to_owned());
    Ok(())
}

#[cfg(not(unix))]
fn write_service_config_private(
    _state_root: &Path,
    _validated_state_root: &Path,
    target_dir: &Path,
    path: &Path,
    bytes: &[u8],
) -> Result<()> {
    fs::create_dir_all(target_dir).map_err(|error| {
        service_config_write_error(target_dir, "create its state directory", error)
    })?;
    let parent = path.parent().ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "service_config_path_invalid",
            "generated service configuration has no parent directory",
        )
    })?;
    let temporary = parent.join(format!(
        ".{SERVICE_CONFIG_OUTPUT_FILE}.{}.tmp",
        Uuid::new_v4()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(service_config_write_error(path, "write it", error));
    }
    Ok(())
}

#[cfg(unix)]
fn write_service_config_private(
    state_root: &Path,
    validated_state_root: &Path,
    target_dir: &Path,
    path: &Path,
    bytes: &[u8],
) -> Result<()> {
    write_service_config_private_unix(
        state_root,
        validated_state_root,
        target_dir,
        path,
        bytes,
        || {},
    )
}

#[cfg(unix)]
fn write_service_config_private_unix<F>(
    state_root: &Path,
    validated_state_root: &Path,
    target_dir: &Path,
    path: &Path,
    bytes: &[u8],
    after_target_pinned: F,
) -> Result<()>
where
    F: FnOnce(),
{
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, open, openat, renameat};
    use nix::sys::stat::{Mode, mkdirat};
    use nix::unistd::{UnlinkatFlags, unlinkat};

    fn io_error(error: Errno) -> std::io::Error {
        std::io::Error::from_raw_os_error(error as i32)
    }

    fn open_or_create_directory(
        parent: &std::os::fd::OwnedFd,
        name: &std::ffi::OsStr,
        flags: OFlag,
    ) -> std::io::Result<std::os::fd::OwnedFd> {
        match openat(parent, name, flags, Mode::empty()) {
            Ok(directory) => Ok(directory),
            Err(Errno::ENOENT) => {
                match mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(error) => return Err(io_error(error)),
                }
                openat(parent, name, flags, Mode::empty()).map_err(io_error)
            }
            Err(error) => Err(io_error(error)),
        }
    }

    fn open_absolute_directory(path: &Path, flags: OFlag) -> std::io::Result<std::os::fd::OwnedFd> {
        let mut current = open(Path::new("/"), flags, Mode::empty()).map_err(io_error)?;
        for part in path.components() {
            match part {
                std::path::Component::RootDir => {}
                std::path::Component::Normal(name) => {
                    current = open_or_create_directory(&current, name, flags)?;
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "state path is not normalized",
                    ));
                }
            }
        }
        Ok(current)
    }

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    // Traverse the exact path resolved during validation with O_NOFOLLOW.
    // Re-resolving the lexical state root here would reopen the
    // validation-to-write race, while traversing the lexical path directly
    // would reject stable platform aliases such as macOS `/var` -> `/private/var`.
    let state_fd = open_absolute_directory(validated_state_root, flags).map_err(|error| {
        service_config_write_error(state_root, "pin its trusted state root", error)
    })?;
    let relative_target = target_dir.strip_prefix(state_root).map_err(|error| {
        service_config_write_error(
            target_dir,
            "confine its state directory",
            std::io::Error::other(error),
        )
    })?;
    let mut target_fd = state_fd;
    for part in relative_target.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(service_config_write_error(
                target_dir,
                "confine its state directory",
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "target path is not normalized",
                ),
            ));
        };
        target_fd = open_or_create_directory(&target_fd, name, flags).map_err(|error| {
            service_config_write_error(target_dir, "open its state directory", error)
        })?;
    }

    after_target_pinned();

    let temporary_name = format!(".{SERVICE_CONFIG_OUTPUT_FILE}.{}.tmp", Uuid::new_v4());
    let output_name = path
        .file_name()
        .expect("validated service config target has a filename");
    let temporary_fd = openat(
        &target_fd,
        temporary_name.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|error| {
        service_config_write_error(path, "create its private temporary file", io_error(error))
    })?;
    let mut file = std::fs::File::from(temporary_fd);
    let result = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        renameat(&target_fd, temporary_name.as_str(), &target_fd, output_name).map_err(io_error)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = unlinkat(
            &target_fd,
            temporary_name.as_str(),
            UnlinkatFlags::NoRemoveDir,
        );
        return Err(service_config_write_error(path, "write it", error));
    }
    Ok(())
}

fn service_config_write_error(path: &Path, operation: &str, error: std::io::Error) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "service_config_write_failed",
        format!(
            "could not {operation} for generated service configuration {}: {error}",
            path.display()
        ),
    )
    .with_suggestion("Fix XDG state-directory permissions, then retry the stack command.")
}

fn claim_attachment_name(
    claimed_names: &mut BTreeMap<String, String>,
    name: &str,
    source: &str,
) -> Result<()> {
    if let Some(previous) = claimed_names.insert(name.to_owned(), source.to_owned()) {
        return Err(StackErrorCode::WorkspaceManifestInvalid.error(format!(
            "environment variable `{name}` is produced by both {previous} and {source}"
        )));
    }
    Ok(())
}

fn insert_expanded_value(
    values: &mut BTreeMap<String, String>,
    templates: &mut BTreeMap<String, String>,
    name: &str,
    expanded: ExpandedTemplate,
) {
    if expanded.was_template {
        templates.insert(name.to_owned(), expanded.value);
    } else {
        values.insert(name.to_owned(), expanded.value);
    }
}

#[allow(dead_code)]
struct ExpandedTemplate {
    value: String,
    was_template: bool,
}

fn expand_template_value(
    input: &str,
    current: &ResolvedBinding,
    bindings_by_name: &BTreeMap<&str, &ResolvedBinding>,
    namespace: &str,
    env_name: &str,
) -> Result<ExpandedTemplate> {
    let trimmed = input.trim_start();
    if matches!(trimmed.as_bytes().first(), Some(b'{' | b'['))
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
    {
        return Ok(ExpandedTemplate {
            value: input.to_owned(),
            was_template: false,
        });
    }

    let mut output = String::with_capacity(input.len());
    let mut remainder = input;
    let mut was_template = false;

    loop {
        let Some(open) = remainder.find('{') else {
            if remainder.contains('}') {
                return Err(unknown_template_reference(
                    current,
                    env_name,
                    input,
                    "unmatched `}`",
                ));
            }
            output.push_str(remainder);
            break;
        };
        if remainder.find('}').is_some_and(|close| close < open) {
            return Err(unknown_template_reference(
                current,
                env_name,
                input,
                "unmatched `}`",
            ));
        }

        let (literal, placeholder_and_rest) = remainder.split_at(open);
        output.push_str(literal);
        if let Some(length) = json_literal_prefix_length(placeholder_and_rest) {
            output.push_str(&placeholder_and_rest[..length]);
            remainder = &placeholder_and_rest[length..];
            continue;
        }
        if literal.ends_with('$') {
            let Some(close) = placeholder_and_rest.find('}') else {
                output.push_str(placeholder_and_rest);
                break;
            };
            output.push_str(&placeholder_and_rest[..=close]);
            remainder = &placeholder_and_rest[close + 1..];
            continue;
        }

        let Some(close) = placeholder_and_rest.find('}') else {
            let reference = &placeholder_and_rest[1..];
            if !looks_like_unknown_placeholder(reference) {
                output.push_str(placeholder_and_rest);
                break;
            }
            return Err(unknown_template_reference(
                current,
                env_name,
                input,
                "unmatched `{`",
            ));
        };
        let placeholder = &placeholder_and_rest[1..close];
        if placeholder.contains('{') {
            return Err(unknown_template_reference(
                current,
                env_name,
                input,
                "nested `{`",
            ));
        }

        let replacement = match placeholder {
            "url" => current.wire.url.as_deref(),
            "namespace" => Some(namespace),
            reference => reference.strip_suffix(".url").and_then(|binding_name| {
                (!binding_name.is_empty()
                    && current.consumes.iter().any(|name| name == binding_name))
                .then(|| bindings_by_name.get(binding_name).copied())
                .flatten()
                .filter(|binding| binding.wire.mode != BindingMode::Off)
                .and_then(|binding| binding.wire.url.as_deref())
            }),
        };

        let Some(replacement) = replacement else {
            if looks_like_unknown_placeholder(placeholder) {
                return Err(unknown_template_reference(
                    current,
                    env_name,
                    input,
                    placeholder,
                ));
            }
            output.push_str(&placeholder_and_rest[..=close]);
            remainder = &placeholder_and_rest[close + 1..];
            continue;
        };

        output.push_str(replacement);
        was_template = true;
        remainder = &placeholder_and_rest[close + 1..];
    }

    Ok(ExpandedTemplate {
        value: output,
        was_template,
    })
}

fn json_literal_prefix_length(input: &str) -> Option<usize> {
    if !matches!(input.as_bytes().first(), Some(b'{' | b'[')) {
        return None;
    }
    let mut values = serde_json::Deserializer::from_str(input).into_iter::<serde_json::Value>();
    match values.next()? {
        Ok(serde_json::Value::Object(_) | serde_json::Value::Array(_)) => {
            Some(values.byte_offset())
        }
        _ => None,
    }
}

fn looks_like_template_reference(reference: &str) -> bool {
    !reference.is_empty()
        && reference.split('.').all(|segment| {
            let mut characters = segment.chars();
            characters
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && characters.all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '_' | '-')
                })
        })
}

fn looks_like_malformed_template_reference(reference: &str) -> bool {
    reference.is_empty()
        || reference.contains('{')
        || reference.contains("..")
        || reference.starts_with('.')
        || reference.ends_with('.')
        || reference.split('.').any(|segment| {
            segment == "url"
                || segment == "namespace"
                || segment.starts_with("url")
                || segment.starts_with("namespace")
        })
}

fn looks_like_unknown_placeholder(reference: &str) -> bool {
    looks_like_template_reference(reference)
        || looks_like_malformed_template_reference(reference)
        || reference
            .chars()
            .any(|character| character.is_ascii_alphabetic() || matches!(character, '_' | '.'))
}

fn unknown_template_reference(
    binding: &ResolvedBinding,
    env_name: &str,
    template: &str,
    reference: &str,
) -> RepoboxError {
    StackErrorCode::UnknownTemplateReference.error(format!(
        "binding `{}` env `{env_name}` template `{template}` cannot resolve `{{{reference}}}`",
        binding.wire.name
    ))
}

fn validate_consumes_acyclic(table: &BindingTable) -> Result<()> {
    let bindings = table
        .bindings
        .iter()
        .filter(|binding| binding.wire.mode != BindingMode::Off)
        .map(|binding| (binding.wire.name.as_str(), binding))
        .collect::<BTreeMap<_, _>>();
    let mut states = BTreeMap::<&str, u8>::new();
    let mut path = Vec::<&str>::new();

    for name in bindings.keys().copied() {
        visit_consumes(name, &bindings, &mut states, &mut path)?;
    }
    Ok(())
}

fn visit_consumes<'a>(
    name: &'a str,
    bindings: &BTreeMap<&'a str, &'a ResolvedBinding>,
    states: &mut BTreeMap<&'a str, u8>,
    path: &mut Vec<&'a str>,
) -> Result<()> {
    match states.get(name) {
        Some(2) => return Ok(()),
        Some(1) => {
            let start = path.iter().position(|entry| *entry == name).unwrap_or(0);
            let mut cycle = path[start..].to_vec();
            cycle.push(name);
            return Err(StackErrorCode::BindingCycleDetected.error(format!(
                "workspace bindings form a consumes cycle: {}",
                cycle.join(" -> ")
            )));
        }
        _ => {}
    }

    states.insert(name, 1);
    path.push(name);
    let binding = bindings.get(name).expect("binding is indexed");
    for consumed in &binding.consumes {
        if bindings.contains_key(consumed.as_str()) {
            visit_consumes(consumed, bindings, states, path)?;
        }
    }
    path.pop();
    states.insert(name, 2);
    Ok(())
}

fn stack_plan(
    context: &WorkspaceContext,
    table: &BindingTable,
    operation: &str,
    environment_variables: Vec<EnvAssignment>,
    generated_config: Option<&GeneratedServiceConfigPlan>,
) -> StackPlan {
    let warnings = table
        .guard_outcomes
        .iter()
        .filter(|outcome| outcome.severity == GuardSeverity::Warn)
        .map(|outcome| StackWarning {
            code: outcome.guard.as_str().to_owned(),
            message: outcome.reason.clone(),
            suggestion: None,
        })
        .collect();
    let mut provider_calls = if table.bindings.iter().any(|binding| {
        binding.wire.kind == repobox_core::stack::BindingKind::State
            && table.reachability.contains(&binding.wire.name)
            && binding.wire.mode == BindingMode::Branch
    }) {
        [
            ("xata", "create_branch"),
            ("repobox", "stamp_identity"),
            ("repobox", "ensure_runtime_role"),
            ("repobox", "run_preflight"),
            ("repobox", "handoff_credentials"),
        ]
        .into_iter()
        .map(|(provider, action)| PlannedCall {
            provider: provider.to_owned(),
            action: action.to_owned(),
            resource: "postgres".to_owned(),
        })
        .collect()
    } else {
        Vec::new()
    };
    for binding in &table.bindings {
        if binding.wire.mode != BindingMode::Image {
            continue;
        }
        let Some(digest) = binding.wire.image_digest.as_deref() else {
            continue;
        };
        let Some(image) = context
            .config
            .bindings
            .get(&binding.wire.name)
            .and_then(|config| config.image.as_ref())
        else {
            continue;
        };
        provider_calls.push(PlannedCall {
            provider: "registry".to_owned(),
            action: "pull".to_owned(),
            resource: format!(
                "{}/{}@{digest}",
                image.registry.trim(),
                image.repository.trim()
            ),
        });
    }
    StackPlan {
        operation: operation.to_owned(),
        workspace: table.workspace.clone(),
        workspace_id: context.config.workspace.id.to_string(),
        environment: table.environment.clone(),
        bindings: table
            .bindings
            .iter()
            .map(|binding| binding.wire.clone())
            .collect(),
        isolation: table.isolation.clone(),
        environment_variables,
        warnings,
        provider_calls,
        generated_artifacts: generated_config
            .into_iter()
            .map(|plan| plan.target_path.display().to_string())
            .collect(),
        runtime: table.resolved_hosted_runtime(),
    }
}

/// Map private resolver state into the AX-3-owned public status contract.
///
/// Only the already-sanitized wire row crosses the output boundary. Resolver
/// metadata such as roles, attachment descriptors, build arguments, and
/// resolved environment values is intentionally unreachable from this map.
pub(crate) fn stack_status_from_table(
    table: &BindingTable,
    observations: &BTreeMap<String, BindingObservation>,
) -> StackStatus {
    let bindings = table
        .bindings
        .iter()
        .map(|resolved| {
            let observation = observations
                .get(&resolved.wire.name)
                .cloned()
                .unwrap_or_default();
            StackStatusBinding {
                binding: resolved.wire.clone(),
                health_state: observation.health,
                pid: observation.pid,
                detail: observation.detail,
            }
        })
        .collect();

    StackStatus {
        workspace: table.workspace.clone(),
        environment: table.environment.clone(),
        bindings,
        isolation: table.isolation.clone(),
        runtime: table.resolved_hosted_runtime(),
    }
}

fn unix_time_ms() -> Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            StackErrorCode::StackStateInvalid
                .error(format!("system clock precedes Unix epoch: {error}"))
        })?;
    u64::try_from(elapsed.as_millis()).map_err(|_| {
        StackErrorCode::StackStateInvalid
            .error("current timestamp exceeds the durable stack-state range")
    })
}

fn stack_state_path(context: &WorkspaceContext, environment: &str) -> PathBuf {
    context
        .paths
        .workspace_state(context.config.workspace.id, environment)
        .join("stack")
        .join("state.json")
}

async fn prepare_compose_supervisor(
    context: &WorkspaceContext,
    table: &BindingTable,
    _environment: &StackEnvironment,
    invocation_id: &str,
) -> Result<Option<(RuntimeSupervisor, PersistedRuntimeState)>> {
    let local_states = table
        .bindings
        .iter()
        .filter(|binding| {
            binding.wire.kind == BindingKind::State
                && binding.wire.mode == BindingMode::Local
                && table.reachability.local_states.contains(&binding.wire.name)
        })
        .collect::<Vec<_>>();
    if local_states.is_empty() {
        return Ok(None);
    }

    let project_name = provider_branch_name(context.config.workspace.id, &table.environment)?;
    let services = local_states
        .iter()
        .map(|binding| {
            let local = binding
                .state_local
                .as_ref()
                .expect("reachable local state was validated");
            GeneratedService {
                name: binding.wire.name.clone(),
                member: binding.wire.name.clone(),
                image: local.image.clone(),
                build: None,
                command: Some(local.command.clone()),
                ports: vec![format!(
                    "{}:{}",
                    local.host_port.expect("reachable host port was validated"),
                    local
                        .container_port
                        .expect("reachable container port was validated")
                )],
                // State attachment variables describe how code reaches this service and are
                // deliberately absent here; these are the container's own declared inputs.
                // Only the names are written to the generated file — the values travel in
                // Compose's process environment, so no value reaches disk.
                environment_keys: local.environment.keys().cloned().collect(),
                depends_on: binding
                    .consumes
                    .iter()
                    .filter(|name| table.reachability.local_states.contains(*name))
                    .cloned()
                    .collect(),
                healthcheck: local
                    .healthcheck
                    .as_ref()
                    .map(|healthcheck| GeneratedHealthcheck {
                        test: healthcheck.test.clone(),
                        interval_seconds: healthcheck.interval_seconds,
                        timeout_seconds: healthcheck.timeout_seconds,
                        retries: healthcheck.retries,
                        start_period_seconds: healthcheck.start_period_seconds,
                    }),
            }
        })
        .collect::<Vec<_>>();
    let generated = generate_project(&GeneratedComposeSpec {
        project_name: project_name.clone(),
        services,
    })?;
    let compose_environment = local_state_compose_environment(local_states.iter().copied())?;
    let generated_path = context
        .paths
        .workspace_state(context.config.workspace.id, &table.environment)
        .join("compose.generated.yml");
    write_generated_compose(&generated_path, generated.as_bytes())?;

    let unbound = ComposeRuntime::new(
        &context.workspace_root,
        vec![generated_path],
        Vec::new(),
        &project_name,
        BTreeSet::new(),
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .with_start_wait_timeout(LOCAL_STATE_START_WAIT_TIMEOUT);
    let identity =
        RuntimeCleanupIdentity::new(invocation_id, &project_name, "compose", &project_name, None)?;
    let identity = unbound
        .prepare_cleanup_identity(identity, &compose_environment)
        .await?;
    let driver = unbound.with_cleanup_identity(identity.clone())?;
    let persisted = PersistedRuntimeState {
        name: project_name.clone(),
        member: table.workspace.clone(),
        driver: "compose".to_owned(),
        cleanup_identity: identity.clone(),
        cleanup_report: RuntimeCleanupReport::default(),
        cleanup_complete: false,
    };
    let supervised = SupervisedInstance {
        name: project_name,
        member: table.workspace.clone(),
        driver: Box::new(driver),
        environment: compose_environment,
        cleanup_identity: identity,
        kind: RuntimeGroupKind::Compose,
    };
    Ok(Some((RuntimeSupervisor::new(vec![supervised]), persisted)))
}

/// Block until every reachable local state holds a connection open on its
/// published host port, so a code binding is never launched into a window where
/// its database is listening but not yet answering.
///
/// A bare TCP connect is not evidence of readiness. Docker's userland proxy
/// accepts on a published port as soon as the container exists, so a connect
/// against a Postgres that is still running `initdb` succeeds in well under a
/// millisecond and is then reset — measured at 0.13 ms against a container that
/// stayed unusable for another 1.3 seconds. What distinguishes the two is
/// whether the peer *keeps* the connection: a ready server either greets us or
/// stays silent, while one that is still starting hangs up at once.
async fn await_local_state_readiness(
    table: &BindingTable,
    cancellation: &OperationCancellation,
) -> Result<()> {
    for binding in &table.bindings {
        if binding.wire.kind != BindingKind::State
            || binding.wire.mode != BindingMode::Local
            || !table.reachability.local_states.contains(&binding.wire.name)
        {
            continue;
        }
        let port = binding
            .state_local
            .as_ref()
            .and_then(|local| local.host_port)
            .expect("reachable local state host port was validated");
        let Some(timeout) = local_state_ready_timeout() else {
            return Ok(());
        };
        await_port_ready(&binding.wire.name, port, timeout, cancellation).await?;
    }
    Ok(())
}

/// The readiness budget, adjustable only by a debug binary under test, using the
/// same debug-only convention as `REPOBOX_TEST_STACK_CRASH_STAGE`.
///
/// A shortened budget lets the refusal path be exercised without a minute of
/// wall clock. Zero waives the wait outright, which is what a hermetic test of
/// some *other* part of the live start path needs: its Docker is a shim, so no
/// local state ever answers.
fn local_state_ready_timeout() -> Option<Duration> {
    if cfg!(debug_assertions)
        && let Ok(seconds) = env::var("REPOBOX_TEST_LOCAL_STATE_READY_SECONDS")
        && let Ok(seconds) = seconds.parse::<u64>()
    {
        return (seconds > 0).then(|| Duration::from_secs(seconds));
    }
    Some(LOCAL_STATE_READY_TIMEOUT)
}

async fn await_port_ready(
    name: &str,
    port: u16,
    timeout: Duration,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    let expired = || {
        StackErrorCode::LocalStateNotReady.error(format!(
            "local state `{name}` did not answer on 127.0.0.1:{port} within {} seconds",
            timeout.as_secs()
        ))
    };
    loop {
        cancellation.check()?;
        if tokio::time::Instant::now() >= deadline {
            return Err(expired());
        }
        // Racing the probe against cancellation is what makes a wedged port
        // interruptible: a connection to a published port that drops packets
        // neither succeeds nor fails, it simply never answers.
        tokio::select! {
            held = local_state_holds_connection(port, deadline) => {
                if held {
                    return Ok(());
                }
            }
            () = cancellation.cancelled() => {}
        }
        cancellation.check()?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(expired());
        }
        tokio::time::sleep(LOCAL_STATE_READY_INTERVAL.min(remaining)).await;
    }
}

/// Whether the peer on `port` keeps a fresh connection rather than hanging up.
///
/// Every wait here is bounded by `deadline`, including the connect. A published
/// port that silently drops packets would otherwise block until the operating
/// system abandons the handshake — around two minutes on Linux, far past any
/// budget this caller set.
async fn local_state_holds_connection(port: u16, deadline: tokio::time::Instant) -> bool {
    use tokio::io::AsyncReadExt as _;

    let connect = deadline.saturating_duration_since(tokio::time::Instant::now());
    if connect.is_zero() {
        return false;
    }
    let stream = tokio::time::timeout(connect, tokio::net::TcpStream::connect(("127.0.0.1", port)));
    let Ok(Ok(mut stream)) = stream.await else {
        return false;
    };
    let hold =
        LOCAL_STATE_READY_HOLD.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
    let mut probe = [0_u8; 1];
    match tokio::time::timeout(hold, stream.read(&mut probe)).await {
        // Silence for the whole hold window: the peer is waiting for us to
        // speak. A window the deadline cut short proves nothing either way, so
        // it is not readiness.
        Err(_elapsed) => hold >= LOCAL_STATE_READY_HOLD,
        // The peer greeted us, which only a started server does.
        Ok(Ok(count)) => count > 0,
        // A clean EOF or a reset is the still-starting server hanging up.
        Ok(Err(_)) => false,
    }
}

fn write_generated_compose(path: &Path, contents: &[u8]) -> Result<()> {
    RepoboxPaths::ensure_parent(path)?;
    let parent = path.parent().ok_or_else(|| {
        invalid_stack_state(format!(
            "generated Compose path {} has no parent",
            path.display()
        ))
    })?;
    let temporary = parent.join(format!(".compose-{}.tmp", Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn persisted_compose_supervisor(
    context: &WorkspaceContext,
    state: &PersistedStackState,
) -> Result<Option<RuntimeSupervisor>> {
    let generated_path = context
        .paths
        .workspace_state(context.config.workspace.id, &state.status.environment)
        .join("compose.generated.yml");
    let mut instances = Vec::new();
    for runtime in &state.runtimes {
        if runtime.driver != "compose" {
            continue;
        }
        let project_name = runtime.cleanup_identity.driver_resource_id.clone();
        let driver = ComposeRuntime::new(
            &context.workspace_root,
            vec![generated_path.clone()],
            Vec::new(),
            &project_name,
            BTreeSet::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .with_cleanup_identity(runtime.cleanup_identity.clone())?;
        instances.push(SupervisedInstance {
            name: runtime.name.clone(),
            member: runtime.member.clone(),
            driver: Box::new(driver),
            environment: BTreeMap::new(),
            cleanup_identity: runtime.cleanup_identity.clone(),
            kind: RuntimeGroupKind::Compose,
        });
    }
    Ok((!instances.is_empty()).then(|| RuntimeSupervisor::new(instances)))
}

async fn cleanup_runtime_supervisor_and_persist(
    state_path: &Path,
    expected: &StackInvocationIdentity,
    supervisor: &RuntimeSupervisor,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let attempt = supervisor.cleanup_all_detailed(cancellation).await;
    persist_runtime_cleanup_attempt(state_path, expected, &attempt)?;
    finish_runtime_cleanup_attempt(&attempt)
}

fn persist_runtime_cleanup_attempt(
    state_path: &Path,
    expected: &StackInvocationIdentity,
    attempt: &SupervisedCleanupAttempt,
) -> Result<()> {
    with_stack_lock(state_path, || {
        persist_runtime_cleanup_attempt_locked(state_path, expected, attempt)
    })
}

fn persist_runtime_cleanup_attempt_locked(
    state_path: &Path,
    expected: &StackInvocationIdentity,
    attempt: &SupervisedCleanupAttempt,
) -> Result<()> {
    let mut current = read_stack_state(state_path)?;
    if current.invocation_identity() != *expected {
        return Err(invalid_stack_state(
            "runtime cleanup journal was replaced before report persistence",
        ));
    }
    for runtime in &mut current.runtimes {
        if let Some(report) = attempt.report.instances.get(&runtime.name) {
            runtime.cleanup_report = report.clone();
            runtime.cleanup_complete = report.remaining.is_empty()
                && !attempt
                    .failures
                    .iter()
                    .any(|failure| failure.starts_with(&format!("{} (", runtime.name)));
        }
    }
    write_stack_state(state_path, &current)
}

fn finish_runtime_cleanup_attempt(attempt: &SupervisedCleanupAttempt) -> Result<()> {
    if !attempt.failures.is_empty() {
        return Err(StackErrorCode::RuntimeSupervisorStopFailed.error(format!(
            "runtime cleanup failed for instance(s): {}",
            attempt.failures.join(", ")
        )));
    }
    if !attempt.report.is_complete() {
        return Err(StackErrorCode::RuntimeSupervisorCleanupIncomplete
            .error("exact-owned runtime resources remain after stack cleanup"));
    }
    Ok(())
}

fn sanitize_public_url(value: &str) -> Option<String> {
    let mut url = url::Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

fn sanitize_status(mut status: StackStatus) -> StackStatus {
    for row in &mut status.bindings {
        row.binding.health = None;
        row.detail = None;
        row.binding.url = row.binding.url.as_deref().and_then(sanitize_public_url);
        row.binding.publishes.retain(|_, value| {
            if !value.contains("://") {
                return true;
            }
            if let Some(sanitized) = sanitize_public_url(value) {
                *value = sanitized;
                true
            } else {
                false
            }
        });
    }
    status
}

fn invalid_stack_state(message: impl Into<String>) -> RepoboxError {
    StackErrorCode::StackStateInvalid.error(message)
}

fn validate_persisted_state(state: &PersistedStackState) -> Result<()> {
    if state.state_version != STACK_STATE_VERSION {
        return Err(invalid_stack_state(format!(
            "unsupported stack state version {}; expected {STACK_STATE_VERSION}",
            state.state_version
        )));
    }
    let valid_invocation_id = Uuid::parse_str(&state.invocation_id)
        .is_ok_and(|invocation_id| invocation_id.to_string() == state.invocation_id);
    if !valid_invocation_id {
        return Err(invalid_stack_state(
            "stack state contains an invalid invocation id",
        ));
    }
    let binding_names = state
        .status
        .bindings
        .iter()
        .map(|row| row.binding.name.as_str())
        .collect::<BTreeSet<_>>();
    let mut process_bindings = BTreeSet::new();
    let mut process_ids = BTreeSet::new();
    for process in &state.processes {
        let valid_digest = process.launch_token_sha256.len() == 64
            && process
                .launch_token_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        let valid_phase = match process.phase {
            PersistedProcessPhase::Pending => {
                process.supervisor_pid.is_none()
                    && process.process_group_id.is_none()
                    && process.supervisor_start_identity.is_none()
                    && process.workload_pid.is_none()
                    && process.workload_start_identity.is_none()
                    && process.started_at_unix_ms.is_none()
                    && process.native_control.is_none()
            }
            PersistedProcessPhase::SupervisorRegistered => {
                matches!(
                    (process.supervisor_pid, process.process_group_id),
                    (Some(pid), Some(group)) if pid > 0 && i32::try_from(pid).ok() == Some(group)
                ) && process
                    .supervisor_start_identity
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
                    && process.workload_pid.is_none()
                    && process.workload_start_identity.is_none()
                    && process.started_at_unix_ms.is_none()
                    && process.native_control.is_none()
            }
            PersistedProcessPhase::Running => {
                matches!(
                    (process.supervisor_pid, process.process_group_id),
                    (Some(pid), Some(group)) if pid > 0 && i32::try_from(pid).ok() == Some(group)
                ) && process
                    .supervisor_start_identity
                    .as_deref()
                    .is_some_and(|value| !value.is_empty())
                    && process.workload_pid.is_some_and(|pid| pid > 0)
                    && process
                        .workload_start_identity
                        .as_deref()
                        .is_some_and(|value| !value.is_empty())
                    && process.started_at_unix_ms.is_some()
            }
        };
        let valid_native = process.native_control.as_ref().is_none_or(|native| {
            let endpoint = Path::new(&native.endpoint_name);
            let simple_endpoint = !native.endpoint_name.is_empty()
                && native.endpoint_name.len() <= 96
                && endpoint
                    .parent()
                    .is_some_and(|parent| parent.as_os_str().is_empty())
                && endpoint.file_name().is_some()
                && !native.endpoint_name.contains("..")
                && native.socket_inode > 0;
            let bounded_retention =
                native.retention.retained_records <= repobox_process::NATIVE_LOG_MAX_RECORDS;
            let valid_group_guard =
                native.group_guard_pid > 0 && !native.group_guard_start_identity.is_empty();
            let consistent = match native.phase {
                PersistedNativePhase::Running => {
                    native.old_pid.is_none()
                        && native.old_start_identity.is_none()
                        && native.replacement_pid.is_none()
                        && native.replacement_start_identity.is_none()
                        && native.replacement_group_guard_pid.is_none()
                        && native.replacement_group_guard_start_identity.is_none()
                        && !native.gate_released
                        && native.exit_classification.is_none()
                        && native.terminal_at_unix_ms.is_none()
                }
                PersistedNativePhase::RestartIntent => {
                    native.restart_generation > 0
                        && native.old_pid.is_some()
                        && native
                            .old_start_identity
                            .as_deref()
                            .is_some_and(|value| !value.is_empty())
                        && native.replacement_pid.is_none()
                        && native.replacement_start_identity.is_none()
                        && native.replacement_group_guard_pid.is_none()
                        && native.replacement_group_guard_start_identity.is_none()
                        && !native.gate_released
                        && native.exit_classification.is_none()
                        && native.terminal_at_unix_ms.is_none()
                }
                PersistedNativePhase::RestartGated => {
                    native.restart_generation > 0
                        && native.old_pid.is_some()
                        && native
                            .old_start_identity
                            .as_deref()
                            .is_some_and(|value| !value.is_empty())
                        && native.replacement_pid.is_some()
                        && native
                            .replacement_start_identity
                            .as_deref()
                            .is_some_and(|value| !value.is_empty())
                        && native
                            .replacement_group_guard_pid
                            .is_some_and(|pid| pid > 0)
                        && native
                            .replacement_group_guard_start_identity
                            .as_deref()
                            .is_some_and(|value| !value.is_empty())
                        && native.exit_classification.is_none()
                        && native.terminal_at_unix_ms.is_none()
                }
                PersistedNativePhase::Exited => {
                    native.old_pid.is_none()
                        && native.old_start_identity.is_none()
                        && native.replacement_pid.is_none()
                        && native.replacement_start_identity.is_none()
                        && native.replacement_group_guard_pid.is_none()
                        && native.replacement_group_guard_start_identity.is_none()
                        && !native.gate_released
                        && native
                            .exit_classification
                            .as_deref()
                            .is_some_and(|value| matches!(value, "success" | "failure" | "signal"))
                        && native.terminal_at_unix_ms.is_some()
                }
            };
            simple_endpoint && bounded_retention && valid_group_guard && consistent
        });
        if process.binding.is_empty()
            || !valid_digest
            || !valid_phase
            || !valid_native
            || !binding_names.contains(process.binding.as_str())
            || !process_bindings.insert(process.binding.as_str())
            || process
                .supervisor_pid
                .is_some_and(|pid| !process_ids.insert(pid))
        {
            return Err(invalid_stack_state(
                "stack state contains invalid or ambiguous process identity metadata",
            ));
        }
    }
    if (state.launch_complete
        && state
            .processes
            .iter()
            .any(|process| process.phase == PersistedProcessPhase::Pending))
        || (!state.launch_complete
            && state
                .processes
                .iter()
                .any(|process| process.phase == PersistedProcessPhase::Running))
    {
        return Err(invalid_stack_state(
            "stack launch gate is inconsistent with its process phases",
        ));
    }
    let mut runtime_names = BTreeSet::new();
    for runtime in &state.runtimes {
        runtime.cleanup_identity.validate()?;
        runtime.cleanup_report.validate()?;
        if runtime.name.is_empty()
            || runtime.member.is_empty()
            || !matches!(runtime.driver.as_str(), "native" | "compose")
            || runtime.driver != runtime.cleanup_identity.driver_kind
            || !runtime_names.insert(runtime.name.as_str())
        {
            return Err(invalid_stack_state(
                "stack state contains invalid or ambiguous runtime cleanup metadata",
            ));
        }
        if runtime.driver == "compose" && runtime.cleanup_identity.authority.is_none() {
            return Err(repobox_process::cleanup_identity_ambiguous(
                "legacy Compose stack state is missing durable cleanup authority",
            ));
        }
        if runtime.driver == "native" && runtime.cleanup_identity.authority.is_some() {
            return Err(invalid_stack_state(
                "native runtime state unexpectedly contains Compose cleanup authority",
            ));
        }
    }
    Ok(())
}

fn read_stack_state(path: &Path) -> Result<PersistedStackState> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(StackErrorCode::StackNotRunning.error(format!(
                "no durable stack state exists at {}",
                path.display()
            )));
        }
        Err(error) => {
            return Err(invalid_stack_state(format!(
                "could not read durable stack state {}: {error}",
                path.display()
            )));
        }
    };
    let state: PersistedStackState = serde_json::from_slice(&contents).map_err(|error| {
        invalid_stack_state(format!(
            "durable stack state {} is corrupt: {error}",
            path.display()
        ))
    })?;
    validate_persisted_state(&state)?;
    Ok(state)
}

fn read_stack_state_if_present(path: &Path) -> Result<Option<PersistedStackState>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(_) => Ok(Some(read_stack_state(path)?)),
        Err(error) => Err(invalid_stack_state(format!(
            "could not inspect durable stack state {}: {error}",
            path.display()
        ))),
    }
}

/// Native `running` from `LiveExact` supervisor or workload liveness.
///
/// Incomplete cleanup journals and recorded image digests are leftover
/// metadata, not a live stack. Compose-only and image-only stacks persist no
/// Native supervisors; those are inspected via `docker compose ps`.
fn local_supervised_stack_is_running(state: &PersistedStackState) -> Result<bool> {
    for process in &state.processes {
        if matches!(
            observe_persisted_supervisor(process)?,
            PersistedSupervisorObservation::LiveExact
        ) || persisted_workload_is_live_exact(process)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn persisted_workload_is_live_exact(process: &PersistedProcessState) -> Result<bool> {
    let Some(pid) = process.workload_pid else {
        return Ok(false);
    };
    let Some(expected) = process.workload_start_identity.as_deref() else {
        return Ok(false);
    };
    Ok(matches!(
        observed_process_start_identity(pid)?,
        Some(observed) if observed == expected
    ))
}

async fn runtime_inspect_is_running(
    compose: Option<&RuntimeSupervisor>,
    image: Option<&ComposeRuntime>,
) -> Result<bool> {
    if let Some(supervisor) = compose {
        for (_, status) in supervisor.status_all().await? {
            if status.running {
                return Ok(true);
            }
        }
    }
    if let Some(runtime) = image {
        return Ok(runtime.status().await?.running);
    }
    Ok(false)
}

async fn local_stack_is_running(
    context: &WorkspaceContext,
    state: &PersistedStackState,
) -> Result<bool> {
    if local_supervised_stack_is_running(state)? {
        return Ok(true);
    }
    let compose = persisted_compose_supervisor(context, state)?;
    let image = image_runtime_for_local_inventory(context, &state.status)?;
    runtime_inspect_is_running(compose.as_ref(), image.as_ref()).await
}

fn write_stack_state(path: &Path, state: &PersistedStackState) -> Result<()> {
    write_stack_state_observed(path, state, None)
}

fn write_stack_state_observed(
    path: &Path,
    state: &PersistedStackState,
    observer: Option<&dyn Fn(&'static str)>,
) -> Result<()> {
    validate_persisted_state(state)?;
    let parent = path.parent().ok_or_else(|| {
        invalid_stack_state(format!("stack state path {} has no parent", path.display()))
    })?;
    fs::create_dir_all(parent).map_err(|error| {
        invalid_stack_state(format!(
            "could not create stack state directory {}: {error}",
            parent.display()
        ))
    })?;
    let temporary = parent.join(format!(".state-{}.tmp", Uuid::new_v4()));
    let write_result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|error| {
            invalid_stack_state(format!(
                "could not create private stack state {}: {error}",
                temporary.display()
            ))
        })?;
        serde_json::to_writer(&mut file, state).map_err(|error| {
            invalid_stack_state(format!("could not encode durable stack state: {error}"))
        })?;
        file.write_all(b"\n").map_err(|error| {
            invalid_stack_state(format!("could not finish durable stack state: {error}"))
        })?;
        file.sync_all().map_err(|error| {
            invalid_stack_state(format!("could not sync durable stack state: {error}"))
        })?;
        if let Some(observer) = observer {
            observer("file_sync");
        }
        fs::rename(&temporary, path).map_err(|error| {
            invalid_stack_state(format!(
                "could not atomically install stack state {}: {error}",
                path.display()
            ))
        })?;
        if let Some(observer) = observer {
            observer("atomic_replace");
        }
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| {
                invalid_stack_state(format!(
                    "could not sync stack state directory {}: {error}",
                    parent.display()
                ))
            })?;
        if let Some(observer) = observer {
            observer("directory_sync");
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

async fn persist_stack_state_before_runtime_start<I, F, T>(
    path: &Path,
    state: &PersistedStackState,
    observer: &dyn Fn(&'static str),
    inspect: I,
    operation: F,
) -> Result<T>
where
    I: Future<Output = Result<()>>,
    F: Future<Output = T>,
{
    write_stack_state_observed(path, state, Some(observer))?;
    observer("pre_start_inspection");
    inspect.await?;
    Ok(operation.await)
}

fn launch_token_digest(token: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(token.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            let _ = write!(output, "{byte:02x}");
            output
        })
}

fn constant_time_equal(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0_u8, |difference, (left, right)| {
                difference | (left ^ right)
            })
            == 0
}

pub(crate) fn register_stack_supervisor(path: &Path, binding: &str, token: &str) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let process = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .ok_or_else(|| invalid_stack_state("supervisor binding has no launch intent"))?;
        if process.phase != PersistedProcessPhase::Pending
            || !constant_time_equal(&process.launch_token_sha256, &launch_token_digest(token))
        {
            return Err(invalid_stack_state(
                "supervisor launch token did not match its intent",
            ));
        }
        let pid = std::process::id();
        process.phase = PersistedProcessPhase::SupervisorRegistered;
        process.supervisor_pid = Some(pid);
        process.process_group_id = Some(
            i32::try_from(pid)
                .map_err(|_| invalid_stack_state("supervisor pid exceeds platform range"))?,
        );
        process.supervisor_start_identity = Some(process_start_identity(pid)?);
        write_stack_state(path, &state)
    })
}

pub(crate) fn unregister_stack_supervisor(path: &Path, binding: &str) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let original_len = state.processes.len();
        state.processes.retain(|process| process.binding != binding);
        if state.processes.len() == original_len {
            return Err(invalid_stack_state(
                "supervisor binding has no launch intent to clear",
            ));
        }
        write_stack_state(path, &state)
    })
}

pub(crate) async fn await_stack_launch_authorization(path: &Path, binding: &str) -> Result<()> {
    let deadline = tokio::time::Instant::now() + STACK_LOCK_TIMEOUT;
    loop {
        let authorized = with_stack_lock(path, || {
            let state = read_stack_state(path)?;
            Ok(state.launch_complete
                && state.processes.iter().any(|process| {
                    process.binding == binding
                        && process.phase == PersistedProcessPhase::SupervisorRegistered
                }))
        })?;
        if authorized {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            with_stack_lock(path, || {
                let mut state = read_stack_state(path)?;
                if !state.launch_complete {
                    state.processes.retain(|process| process.binding != binding);
                    write_stack_state(path, &state)?;
                }
                Ok(())
            })?;
            return Err(invalid_stack_state(
                "supervisor launch gate was not authorized",
            ));
        }
        tokio::time::sleep(STACK_LOCK_BACKOFF).await;
    }
}

pub(crate) struct NativeWorkloadRecord {
    pub(crate) workload_pid: u32,
    pub(crate) endpoint_name: String,
    pub(crate) socket_device: u64,
    pub(crate) socket_inode: u64,
    pub(crate) group_guard_pid: u32,
    pub(crate) inject_write_failure: bool,
}

pub(crate) fn record_stack_workload(
    path: &Path,
    binding: &str,
    record: NativeWorkloadRecord,
) -> Result<()> {
    let NativeWorkloadRecord {
        workload_pid,
        endpoint_name,
        socket_device,
        socket_inode,
        group_guard_pid,
        inject_write_failure,
    } = record;
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let process = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .ok_or_else(|| invalid_stack_state("workload binding has no supervisor"))?;
        if process.phase != PersistedProcessPhase::SupervisorRegistered || !state.launch_complete {
            return Err(invalid_stack_state("workload launch was not authorized"));
        }
        process.phase = PersistedProcessPhase::Running;
        process.workload_pid = Some(workload_pid);
        process.workload_start_identity = Some(process_start_identity(workload_pid)?);
        process.started_at_unix_ms = Some(unix_time_ms()?);
        process.native_control = Some(PersistedNativeControl {
            endpoint_name,
            socket_device,
            socket_inode,
            phase: PersistedNativePhase::Running,
            restart_generation: 0,
            group_guard_pid,
            group_guard_start_identity: process_start_identity(group_guard_pid)?,
            old_pid: None,
            old_start_identity: None,
            replacement_pid: None,
            replacement_start_identity: None,
            replacement_group_guard_pid: None,
            replacement_group_guard_start_identity: None,
            gate_released: false,
            exit_classification: None,
            terminal_at_unix_ms: None,
            retention: repobox_process::NativeRetentionCounters::default(),
        });
        if cfg!(debug_assertions) && inject_write_failure {
            return Err(invalid_stack_state(
                "injected Native workload record write failure",
            ));
        }
        write_stack_state(path, &state)
    })
}

#[derive(Clone, Debug)]
pub(crate) struct NativeJournalView {
    pub(crate) identity: repobox_process::NativeControlIdentity,
    pub(crate) phase: &'static str,
    pub(crate) retention: repobox_process::NativeRetentionCounters,
}

fn verified_native_view(
    path: &Path,
    binding: &str,
    claim: IdentityClaim,
) -> Result<NativeJournalView> {
    let state = read_stack_state(path)?;
    let process = state
        .processes
        .iter()
        .find(|process| process.binding == binding)
        .ok_or_else(|| invalid_stack_state("Native binding is absent from durable state"))?;
    verify_persisted_process_owner(process)?;
    let native = process
        .native_control
        .as_ref()
        .ok_or_else(|| invalid_stack_state("Native binding has no durable endpoint authority"))?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid_stack_state("Native state path has no private parent"))?;
    let endpoint = parent.join(&native.endpoint_name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
        let parent_metadata = fs::symlink_metadata(parent).map_err(|error| {
            invalid_stack_state(format!(
                "could not inspect private Native state directory: {error}"
            ))
        })?;
        if parent_metadata.file_type().is_symlink() || parent_metadata.mode() & 0o777 != 0o700 {
            return Err(invalid_stack_state(
                "Native state directory is not an exact private 0700 directory",
            ));
        }
        let endpoint_metadata = fs::symlink_metadata(&endpoint).map_err(|error| {
            invalid_stack_state(format!(
                "could not inspect durable Native endpoint: {error}"
            ))
        })?;
        if !endpoint_metadata.file_type().is_socket()
            || endpoint_metadata.file_type().is_symlink()
            || endpoint_metadata.mode() & 0o777 != 0o600
            || endpoint_metadata.dev() != native.socket_device
            || endpoint_metadata.ino() != native.socket_inode
            || endpoint_metadata.uid() != parent_metadata.uid()
        {
            return Err(invalid_stack_state(
                "Native endpoint identity or private permissions changed",
            ));
        }
    }
    #[cfg(not(unix))]
    return Err(invalid_stack_state(
        "durable Native endpoints require Linux or macOS",
    ));

    let (guard_pid, guard_identity) = if native.phase == PersistedNativePhase::RestartGated {
        (
            native.replacement_group_guard_pid.ok_or_else(|| {
                invalid_stack_state("Native replacement group guard pid is absent")
            })?,
            native
                .replacement_group_guard_start_identity
                .as_deref()
                .ok_or_else(|| {
                    invalid_stack_state("Native replacement group guard identity is absent")
                })?,
        )
    } else {
        (
            native.group_guard_pid,
            native.group_guard_start_identity.as_str(),
        )
    };
    match observed_process_start_identity(guard_pid)? {
        Some(observed) if observed == guard_identity => {}
        _ => {
            return Err(invalid_stack_state(
                "Native workload group guard identity is stale or reused",
            ));
        }
    }

    let (workload_pid, workload_identity) = if native.phase == PersistedNativePhase::RestartGated {
        (
            native
                .replacement_pid
                .ok_or_else(|| invalid_stack_state("Native replacement pid is absent"))?,
            native
                .replacement_start_identity
                .as_deref()
                .ok_or_else(|| invalid_stack_state("Native replacement identity is absent"))?,
        )
    } else {
        (
            process
                .workload_pid
                .ok_or_else(|| invalid_stack_state("Native workload pid is absent"))?,
            process
                .workload_start_identity
                .as_deref()
                .ok_or_else(|| invalid_stack_state("Native workload start identity is absent"))?,
        )
    };
    // Decided on the recorded identity, and on `claim` only where the platform
    // has no identity to compare — see `identity_still_held`. Both claims reach
    // here: the supervisor reads its own state back after committing a restart
    // and holds the workload's `Child` (`native_journal_view_owned`), while a
    // CLI connecting in holds nothing and must decide from the pid alone
    // (`native_journal_view`). The difference matters only for a zombie on a
    // platform that cannot identify one, which is macOS.
    if native.phase != PersistedNativePhase::Exited
        && !process_identity_still_held(workload_pid, workload_identity, claim)?
    {
        return Err(invalid_stack_state(
            "Native workload identity is stale or has been reused",
        ));
    }
    let phase = match native.phase {
        PersistedNativePhase::Running => "running",
        PersistedNativePhase::RestartIntent => "restart_intent",
        PersistedNativePhase::RestartGated => "restart_gated",
        PersistedNativePhase::Exited => "exited",
    };
    Ok(NativeJournalView {
        identity: repobox_process::NativeControlIdentity {
            invocation_id: state
                .invocation_id
                .parse()
                .map_err(|_| invalid_stack_state("Native invocation id is malformed"))?,
            instance: binding.to_owned(),
            endpoint_name: native.endpoint_name.clone(),
            socket_device: native.socket_device,
            socket_inode: native.socket_inode,
            pid: workload_pid,
            process_start_identity: workload_identity.to_owned(),
        },
        phase,
        retention: native.retention.clone(),
    })
}

#[derive(Clone, Debug)]
pub(crate) struct NativeRestartJournalView {
    pub(crate) phase: &'static str,
    pub(crate) generation: u64,
}

pub(crate) fn native_restart_journal_view(
    path: &Path,
    binding: &str,
) -> Result<NativeRestartJournalView> {
    with_stack_lock(path, || {
        let state = read_stack_state(path)?;
        let native = state
            .processes
            .iter()
            .find(|process| process.binding == binding)
            .and_then(|process| process.native_control.as_ref())
            .ok_or_else(|| invalid_stack_state("Native restart state is absent"))?;
        Ok(NativeRestartJournalView {
            phase: match native.phase {
                PersistedNativePhase::Running => "running",
                PersistedNativePhase::RestartIntent => "restart_intent",
                PersistedNativePhase::RestartGated => "restart_gated",
                PersistedNativePhase::Exited => "exited",
            },
            generation: native.restart_generation,
        })
    })
}

pub(crate) fn native_process_start_identity(pid: u32) -> Result<String> {
    process_start_identity(pid)
}

/// Read a native binding's journal from a process that owns nothing.
///
/// Every CLI invocation is such a caller: it holds no handle on the workload, so
/// it must decide the recorded pid is still the recorded process from the pid
/// alone.
pub(crate) fn native_journal_view(path: &Path, binding: &str) -> Result<NativeJournalView> {
    with_stack_lock(path, || {
        verified_native_view(path, binding, IdentityClaim::Unowned)
    })
}

/// Read a native binding's journal from the supervisor that owns the workload.
///
/// The supervisor holds the workload's `Child` for every phase this view
/// verifies: once it has reaped, it records `exited`, and the verification is
/// skipped for that phase. So an unreaped workload here is provably still its
/// own, whether or not the platform can see a zombie's start identity.
///
/// platform#260: the supervisor's read-back immediately after committing a
/// restart is this caller, and the replacement it just adopted is allowed to
/// have exited already. Reading it as an unowned caller made the commit succeed
/// and the very next line fail with "Native workload identity is stale or has
/// been reused" — on macOS only, because Linux can still match a zombie's
/// identity and macOS cannot.
pub(crate) fn native_journal_view_owned(path: &Path, binding: &str) -> Result<NativeJournalView> {
    with_stack_lock(path, || {
        verified_native_view(path, binding, IdentityClaim::Owned)
    })
}

pub(crate) fn update_native_retention(
    path: &Path,
    binding: &str,
    retention: repobox_process::NativeRetentionCounters,
) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let native = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .and_then(|process| process.native_control.as_mut())
            .ok_or_else(|| invalid_stack_state("Native endpoint state is absent"))?;
        native.retention = retention;
        write_stack_state(path, &state)
    })
}

pub(crate) fn replace_native_group_guard(
    path: &Path,
    binding: &str,
    group_guard_pid: u32,
) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let native = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .and_then(|process| process.native_control.as_mut())
            .ok_or_else(|| invalid_stack_state("Native endpoint state is absent"))?;
        native.group_guard_pid = group_guard_pid;
        native.group_guard_start_identity = process_start_identity(group_guard_pid)?;
        write_stack_state(path, &state)
    })
}

pub(crate) fn record_native_exit(
    path: &Path,
    binding: &str,
    classification: &str,
    retention: repobox_process::NativeRetentionCounters,
) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let native = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .and_then(|process| process.native_control.as_mut())
            .ok_or_else(|| invalid_stack_state("Native endpoint state is absent"))?;
        if !matches!(classification, "success" | "failure" | "signal") {
            return Err(invalid_stack_state("Native exit classification is invalid"));
        }
        native.phase = PersistedNativePhase::Exited;
        native.old_pid = None;
        native.old_start_identity = None;
        native.replacement_pid = None;
        native.replacement_start_identity = None;
        native.replacement_group_guard_pid = None;
        native.replacement_group_guard_start_identity = None;
        native.gate_released = false;
        native.exit_classification = Some(classification.to_owned());
        native.terminal_at_unix_ms = Some(unix_time_ms()?);
        native.retention = retention;
        write_stack_state(path, &state)
    })
}

pub(crate) fn begin_native_restart(path: &Path, binding: &str) -> Result<u64> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let process = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .ok_or_else(|| invalid_stack_state("Native restart binding is absent"))?;
        let old_pid = process
            .workload_pid
            .ok_or_else(|| invalid_stack_state("Native restart has no prior pid"))?;
        let old_identity = process
            .workload_start_identity
            .clone()
            .ok_or_else(|| invalid_stack_state("Native restart has no prior identity"))?;
        let native = process
            .native_control
            .as_mut()
            .ok_or_else(|| invalid_stack_state("Native restart has no endpoint authority"))?;
        if !matches!(
            native.phase,
            PersistedNativePhase::Running | PersistedNativePhase::Exited
        ) {
            return Err(invalid_stack_state("Native restart is already in progress"));
        }
        native.restart_generation = native.restart_generation.saturating_add(1).max(1);
        native.phase = PersistedNativePhase::RestartIntent;
        native.old_pid = Some(old_pid);
        native.old_start_identity = Some(old_identity);
        native.replacement_pid = None;
        native.replacement_start_identity = None;
        native.replacement_group_guard_pid = None;
        native.replacement_group_guard_start_identity = None;
        native.gate_released = false;
        native.exit_classification = None;
        native.terminal_at_unix_ms = None;
        let generation = native.restart_generation;
        write_stack_state(path, &state)?;
        Ok(generation)
    })
}

pub(crate) fn record_native_restart_gated(
    path: &Path,
    binding: &str,
    generation: u64,
    replacement_pid: u32,
    replacement_group_guard_pid: u32,
) -> Result<String> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let native = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .and_then(|process| process.native_control.as_mut())
            .ok_or_else(|| invalid_stack_state("Native restart state is absent"))?;
        if native.phase != PersistedNativePhase::RestartIntent
            || native.restart_generation != generation
        {
            return Err(invalid_stack_state("Native restart generation changed"));
        }
        let identity = process_start_identity(replacement_pid)?;
        native.phase = PersistedNativePhase::RestartGated;
        native.replacement_pid = Some(replacement_pid);
        native.replacement_start_identity = Some(identity.clone());
        native.replacement_group_guard_pid = Some(replacement_group_guard_pid);
        native.replacement_group_guard_start_identity =
            Some(process_start_identity(replacement_group_guard_pid)?);
        write_stack_state(path, &state)?;
        Ok(identity)
    })
}

pub(crate) fn mark_native_restart_gate_released(
    path: &Path,
    binding: &str,
    generation: u64,
) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let native = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .and_then(|process| process.native_control.as_mut())
            .ok_or_else(|| invalid_stack_state("Native restart state is absent"))?;
        if native.phase != PersistedNativePhase::RestartGated
            || native.restart_generation != generation
        {
            return Err(invalid_stack_state(
                "Native restart gate generation changed",
            ));
        }
        native.gate_released = true;
        write_stack_state(path, &state)
    })
}

pub(crate) fn abort_native_restart(
    path: &Path,
    binding: &str,
    generation: u64,
    absent_classification: &str,
    retention: repobox_process::NativeRetentionCounters,
) -> Result<()> {
    with_stack_lock(path, || {
        if !matches!(absent_classification, "success" | "failure" | "signal") {
            return Err(invalid_stack_state(
                "Native restart rollback classification is invalid",
            ));
        }
        let mut state = read_stack_state(path)?;
        let process = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .ok_or_else(|| invalid_stack_state("Native restart binding is absent"))?;
        let native = process
            .native_control
            .as_mut()
            .ok_or_else(|| invalid_stack_state("Native restart state is absent"))?;
        if native.restart_generation != generation
            || !matches!(
                native.phase,
                PersistedNativePhase::RestartIntent | PersistedNativePhase::RestartGated
            )
        {
            return Err(invalid_stack_state(
                "Native restart rollback generation changed",
            ));
        }
        let old_pid = native
            .old_pid
            .ok_or_else(|| invalid_stack_state("Native restart rollback has no old pid"))?;
        let old_identity = native
            .old_start_identity
            .clone()
            .ok_or_else(|| invalid_stack_state("Native restart rollback has no old identity"))?;
        let old_is_exact = observed_process_start_identity(old_pid)?
            .is_some_and(|observed| observed == old_identity);
        if old_is_exact {
            process.workload_pid = Some(old_pid);
            process.workload_start_identity = Some(old_identity);
            native.phase = PersistedNativePhase::Running;
            native.exit_classification = None;
            native.terminal_at_unix_ms = None;
        } else {
            // The exact old identity can disappear naturally between the
            // restart intent fsync and replacement setup. Resolve that race
            // atomically under the journal lock instead of restoring an
            // unverifiable running identity or stranding restart_intent.
            native.phase = PersistedNativePhase::Exited;
            native.exit_classification = Some(absent_classification.to_owned());
            native.terminal_at_unix_ms = Some(unix_time_ms()?);
            native.retention = retention;
        }
        native.old_pid = None;
        native.old_start_identity = None;
        native.replacement_pid = None;
        native.replacement_start_identity = None;
        native.replacement_group_guard_pid = None;
        native.replacement_group_guard_start_identity = None;
        native.gate_released = false;
        write_stack_state(path, &state)
    })
}

pub(crate) fn abort_native_restart_to_exit(
    path: &Path,
    binding: &str,
    generation: u64,
    retention: repobox_process::NativeRetentionCounters,
) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let native = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .and_then(|process| process.native_control.as_mut())
            .ok_or_else(|| invalid_stack_state("Native restart state is absent"))?;
        if native.restart_generation != generation
            || !matches!(
                native.phase,
                PersistedNativePhase::RestartIntent | PersistedNativePhase::RestartGated
            )
        {
            return Err(invalid_stack_state(
                "Native terminal restart rollback generation changed",
            ));
        }
        native.phase = PersistedNativePhase::Exited;
        native.old_pid = None;
        native.old_start_identity = None;
        native.replacement_pid = None;
        native.replacement_start_identity = None;
        native.replacement_group_guard_pid = None;
        native.replacement_group_guard_start_identity = None;
        native.gate_released = false;
        native.exit_classification = Some("failure".to_owned());
        native.terminal_at_unix_ms = Some(unix_time_ms()?);
        native.retention = retention;
        write_stack_state(path, &state)
    })
}

fn commit_native_restart_inner(
    path: &Path,
    binding: &str,
    generation: u64,
    require_live_identity: bool,
) -> Result<()> {
    with_stack_lock(path, || {
        let mut state = read_stack_state(path)?;
        let process = state
            .processes
            .iter_mut()
            .find(|process| process.binding == binding)
            .ok_or_else(|| invalid_stack_state("Native restart binding is absent"))?;
        let native = process
            .native_control
            .as_mut()
            .ok_or_else(|| invalid_stack_state("Native restart state is absent"))?;
        if native.phase != PersistedNativePhase::RestartGated
            || native.restart_generation != generation
        {
            return Err(invalid_stack_state("Native gated restart state changed"));
        }
        let replacement_pid = native
            .replacement_pid
            .ok_or_else(|| invalid_stack_state("Native replacement pid is absent"))?;
        let replacement_identity = native
            .replacement_start_identity
            .clone()
            .ok_or_else(|| invalid_stack_state("Native replacement identity is absent"))?;
        let replacement_guard_pid = native
            .replacement_group_guard_pid
            .ok_or_else(|| invalid_stack_state("Native replacement group guard pid is absent"))?;
        let replacement_guard_identity = native
            .replacement_group_guard_start_identity
            .clone()
            .ok_or_else(|| {
                invalid_stack_state("Native replacement group guard identity is absent")
            })?;
        // The identity question, not the liveness one: this commit's caller
        // still holds the replacement's `Child`, so an exited-but-unreaped
        // replacement is provably its own and its pid cannot have been handed
        // to anyone else. Demanding a *live* identity here raced a workload
        // that is allowed to exit the moment its gate opens (platform#260).
        //
        // The caller that has already reaped the replacement takes the
        // `require_live_identity = false` path instead, where the reap itself is
        // the proof of ownership. Between them the two paths cover every state
        // an owned child can be in, with no window in which neither applies.
        if require_live_identity
            && !process_identity_still_held(
                replacement_pid,
                &replacement_identity,
                IdentityClaim::Owned,
            )?
        {
            return Err(invalid_stack_state(
                "Native gated replacement identity changed",
            ));
        }
        match observed_process_start_identity(replacement_guard_pid)? {
            Some(observed) if observed == replacement_guard_identity => {}
            _ => {
                return Err(invalid_stack_state(
                    "Native replacement group guard identity changed",
                ));
            }
        }
        process.workload_pid = Some(replacement_pid);
        process.workload_start_identity = Some(replacement_identity);
        process.started_at_unix_ms = Some(unix_time_ms()?);
        native.group_guard_pid = replacement_guard_pid;
        native.group_guard_start_identity = replacement_guard_identity;
        native.phase = PersistedNativePhase::Running;
        native.old_pid = None;
        native.old_start_identity = None;
        native.replacement_pid = None;
        native.replacement_start_identity = None;
        native.replacement_group_guard_pid = None;
        native.replacement_group_guard_start_identity = None;
        native.gate_released = false;
        write_stack_state(path, &state)?;
        Ok(())
    })
}

pub(crate) fn commit_native_restart(path: &Path, binding: &str, generation: u64) -> Result<()> {
    commit_native_restart_inner(path, binding, generation, true)
}

pub(crate) fn commit_owned_exited_native_restart(
    path: &Path,
    binding: &str,
    generation: u64,
) -> Result<()> {
    commit_native_restart_inner(path, binding, generation, false)
}

fn remove_stack_state(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(invalid_stack_state(format!(
            "could not remove durable stack state {}: {error}",
            path.display()
        ))),
    }
}

/// Read a lifecycle journal only when it still belongs to the invocation
/// whose processes were observed by the caller.
///
/// The caller must hold the persistent adjacent state lock. The journal may
/// legitimately have been replaced while process shutdown was in progress;
/// in that case the replacement is reported as a non-match.
fn read_stack_state_if_invocation_matches(
    path: &Path,
    expected: &StackInvocationIdentity,
) -> Result<Option<PersistedStackState>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(_) => {
            let current = read_stack_state(path)?;
            if current.invocation_identity() != *expected {
                return Ok(None);
            }
            Ok(Some(current))
        }
        Err(error) => Err(invalid_stack_state(format!(
            "could not inspect durable stack state {}: {error}",
            path.display()
        ))),
    }
}

fn remove_stack_state_if_invocation_matches(
    path: &Path,
    expected: &StackInvocationIdentity,
) -> Result<bool> {
    if read_stack_state_if_invocation_matches(path, expected)?.is_none() {
        return Ok(false);
    }
    remove_stack_state(path)?;
    Ok(true)
}

/// Whether this state records image bindings whose containers may be running.
///
/// The digest is what `stop_image_bindings_from_status` needs to reach them, so
/// a binding without one was never started.
fn state_records_started_image_bindings(state: &PersistedStackState) -> bool {
    state.status.bindings.iter().any(|binding| {
        binding.binding.mode == BindingMode::Image && binding.binding.image_digest.is_some()
    })
}

async fn ensure_stack_state_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => {
            let state = read_stack_state(path)?;
            let intent_only = !state.launch_complete
                && state
                    .processes
                    .iter()
                    .all(|process| process.phase == PersistedProcessPhase::Pending);
            let no_registered_processes = state.processes.is_empty();
            let runtimes_clean = state
                .runtimes
                .iter()
                .all(|runtime| runtime.cleanup_complete);
            if !runtimes_clean {
                return Err(invalid_stack_state(format!(
                    "durable stack state already exists at {}; refusing to orphan its processes",
                    path.display()
                )));
            }
            if intent_only || no_registered_processes {
                // "No supervisors" stopped meaning "nothing is running" when
                // image mode arrived: an image-backed stack owns containers
                // that no supervisor represents, and this journal is the only
                // record of them. Dropping it would orphan them silently.
                if state.launch_complete && state_records_started_image_bindings(&state) {
                    return Err(invalid_stack_state(format!(
                        "durable stack state at {} records digest-pinned image containers; run `repobox stack down` before starting this stack again",
                        path.display()
                    )));
                }
                return remove_stack_state(path);
            }
            let mut any_live_supervisor = false;
            for process in &state.processes {
                match observe_persisted_supervisor(process)? {
                    PersistedSupervisorObservation::LiveExact => any_live_supervisor = true,
                    PersistedSupervisorObservation::IdentityChanged { pid, group } => {
                        return Err(invalid_stack_state(format!(
                            "process {pid} identity changed; refusing to signal process group {group}"
                        )));
                    }
                    PersistedSupervisorObservation::AlreadyGone { .. }
                    | PersistedSupervisorObservation::NotRegistered => {}
                }
            }
            if any_live_supervisor {
                return Err(invalid_stack_state(format!(
                    "durable stack state already exists at {}; refusing to orphan its processes",
                    path.display()
                )));
            }
            // Supervisors are already gone. Reap leftover owned descendants
            // only with journaled group-guard / start-identity authority, then
            // drop the journal once every owned group is absent.
            reap_unsupervised_owned_descendants(path, &state).await?;
            let leftovers_alive = state
                .processes
                .iter()
                .map(owned_descendant_group_is_alive)
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .any(std::convert::identity);
            if leftovers_alive {
                return Err(invalid_stack_state(format!(
                    "durable stack state already exists at {}; refusing to orphan its processes",
                    path.display()
                )));
            }
            remove_stack_state(path)
        }
        Err(error) => Err(invalid_stack_state(format!(
            "could not inspect durable stack state {}: {error}",
            path.display()
        ))),
    }
}

fn ensure_process_lifecycle_supported() -> Result<()> {
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        Ok(())
    } else {
        Err(invalid_stack_state(
            "verified stack process identity is supported only on Linux and macOS",
        ))
    }
}

async fn cleanup_registered_supervisors(
    path: &Path,
    expected: &StackInvocationIdentity,
) -> Result<()> {
    if !stop_registered_supervisors(path, expected).await? {
        // No state belongs to this invocation, so there is nothing to remove
        // and nothing to re-read under the lock.
        return Ok(());
    }
    with_stack_lock(path, || {
        let Some(current) = read_stack_state_if_invocation_matches(path, expected)? else {
            return Ok(());
        };
        // A runtime whose cleanup is not yet proven still needs the journal to
        // find its exact-owned resources again, so the state outlives the
        // supervisors that have already stopped.
        if current
            .runtimes
            .iter()
            .all(|runtime| runtime.cleanup_complete)
        {
            remove_stack_state_if_invocation_matches(path, expected).map(|_| ())
        } else {
            Ok(())
        }
    })
}

/// Drop this invocation's supervisor records while keeping the state itself.
///
/// Used after the supervisors are stopped but something the state still
/// describes — an image container whose stop failed — is running. The records
/// would otherwise make `stack down` refuse before it reaches that container:
/// it proves ownership of every journaled supervisor first, and these are gone.
/// Clearing them does not change the invocation identity, so the retained state
/// is still removable by its owner.
fn forget_registered_processes(path: &Path, expected: &StackInvocationIdentity) -> Result<()> {
    with_stack_lock(path, || {
        let Some(mut state) = read_stack_state_if_invocation_matches(path, expected)? else {
            return Ok(());
        };
        state.processes.clear();
        write_stack_state(path, &state)
    })
}

/// Stop this invocation's registered supervisors and keep the durable state.
///
/// Returns whether state belonging to this invocation was found. Callers that
/// still have something running which only the state can find again — an image
/// container whose stop failed — use this instead of
/// [`cleanup_registered_supervisors`].
async fn stop_registered_supervisors(
    path: &Path,
    expected: &StackInvocationIdentity,
) -> Result<bool> {
    let Some(mut registered) = with_stack_lock(path, || {
        read_stack_state_if_invocation_matches(path, expected)
    })?
    else {
        return Ok(false);
    };
    registered
        .processes
        .retain(|process| process.phase != PersistedProcessPhase::Pending);
    if !registered.processes.is_empty() {
        // Shutdown is permitted only after the durable PID/start-identity pair
        // has been re-read and verified. Unregistered supervisors observe the
        // missing journal and exit without ever starting their workload.
        // An already-gone supervisor is treated as stopped; leftover descendants
        // are reaped only with journaled group-guard / start-identity authority.
        stop_persisted_processes(path, &registered).await?;
    }
    Ok(true)
}

async fn cleanup_failed_stack_launch(
    path: &Path,
    expected: &StackInvocationIdentity,
    runtime: Option<&RuntimeSupervisor>,
    cancellation: &OperationCancellation,
) -> Result<()> {
    // Compose starts before the individual Native workloads, so rollback must first reconcile
    // every registered Native supervisor and only then destructively clean the Compose group.
    let process_cleanup = cleanup_registered_supervisors(path, expected).await;
    let runtime_cleanup = cleanup_runtime_supervisor(path, expected, runtime, cancellation).await;
    combined_rollback_outcome(process_cleanup, runtime_cleanup)?;
    with_stack_lock(path, || {
        remove_stack_state_if_invocation_matches(path, expected).map(|_| ())
    })
}

async fn cleanup_runtime_supervisor(
    path: &Path,
    expected: &StackInvocationIdentity,
    runtime: Option<&RuntimeSupervisor>,
    cancellation: &OperationCancellation,
) -> Result<()> {
    match runtime {
        Some(runtime) => {
            cleanup_runtime_supervisor_and_persist(path, expected, runtime, cancellation).await
        }
        None => Ok(()),
    }
}

/// Fold the Native and Compose rollback outcomes into one result.
///
/// A failure on either side is reported as-is; when both fail the combined
/// refusal names both codes so neither rollback is silently lost.
fn combined_rollback_outcome(
    process_cleanup: Result<()>,
    runtime_cleanup: Result<()>,
) -> Result<()> {
    match (process_cleanup, runtime_cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(native), Err(compose)) => {
            Err(StackErrorCode::RuntimeSupervisorStopFailed.error(format!(
                "Native rollback failed with `{}` and Compose rollback failed with `{}`",
                native.code, compose.code
            )))
        }
    }
}

fn registered_process_state(mut state: PersistedStackState) -> PersistedStackState {
    state
        .processes
        .retain(|process| process.phase != PersistedProcessPhase::Pending);
    state
}

/// What a pid refers to right now.
///
/// The three states are kept apart because two different questions are asked of
/// them and they disagree on the middle one. "Is this workload running?" treats
/// a zombie as gone. "Does this pid still name the process I recorded?" treats a
/// zombie as *yes*: a process that has exited but not been reaped still holds
/// its pid, so nothing else can be behind it until someone waits on it.
#[derive(Debug)]
enum ObservedProcess {
    /// Running, with this start identity.
    Live(String),
    /// Exited and not yet reaped. Its pid is still allocated to it, so nothing
    /// else can be behind that number yet.
    ///
    /// The start identity is carried when the platform still exposes it: Linux
    /// keeps `starttime` in `/proc/<pid>/stat` for a zombie, which is enough to
    /// tell the recorded process from a stranger. macOS reports `None` — a
    /// zombie is invisible to `pidinfo` there — and a caller that cannot prove
    /// ownership another way must then fail closed.
    Zombie(Option<String>),
    /// Nothing is behind the pid; it may already have been handed to someone
    /// else.
    Absent,
}

/// The start identity of a pid, or `None` if no process is *running* behind it.
///
/// A zombie answers `None`: every caller of this is asking about liveness.
fn observed_process_start_identity(pid: u32) -> Result<Option<String>> {
    Ok(match observe_process(pid)? {
        ObservedProcess::Live(identity) => Some(identity),
        ObservedProcess::Zombie(_) | ObservedProcess::Absent => None,
    })
}

/// Who is asking whether a pid is still the recorded process.
///
/// The answer legitimately differs, and only on a zombie. An owner holding an
/// unreaped handle knows the pid cannot have been recycled, because that is
/// what an unreaped process guarantees. A caller holding nothing knows no such
/// thing and has to decide from the pid alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IdentityClaim {
    /// The caller still holds an unreaped handle on this process.
    Owned,
    /// The caller holds nothing; the pid is all it has.
    Unowned,
}

/// Whether an observation still proves the recorded process, for this claimant.
///
/// Pure so the whole matrix is testable without processes or a platform: what
/// the OS can see is [`observe_process`]'s problem, and this is the decision
/// made on top of it.
///
/// The rule is: use the identity whenever the platform still has one, and fall
/// back to ownership only when it does not. So a live process must match, and a
/// zombie whose `starttime` survived must match too — ownership does not excuse
/// a record that disagrees with the process it names, which would be corrupt
/// bookkeeping rather than a race. Only a zombie the platform cannot identify at
/// all rests on the claim.
///
/// Both directions are real failures, which is why neither blanket answer works.
/// Rejecting every zombie makes `stack status`, `stack logs` and the
/// supervisor's own post-commit read answer `stack_state_invalid` during the
/// ordinary window between a workload exiting and its supervisor reaping it —
/// the moment those are most likely to run, and the flake in platform#260.
/// Accepting every zombie lets a stranger that recycled the pid pass as the
/// recorded workload.
///
/// Linux keeps a zombie's `starttime`, so it decides on identity and never
/// needs the claim. macOS cannot see a zombie through `pidinfo` at all, so the
/// claim is the only proof available there — which is why the flake outlived the
/// first fix on that platform alone.
fn identity_still_held(observed: &ObservedProcess, recorded: &str, claim: IdentityClaim) -> bool {
    match observed {
        ObservedProcess::Live(identity) | ObservedProcess::Zombie(Some(identity)) => {
            identity == recorded
        }
        ObservedProcess::Zombie(None) => claim == IdentityClaim::Owned,
        ObservedProcess::Absent => false,
    }
}

/// Whether `pid` still names the recorded process, for this claimant.
fn process_identity_still_held(pid: u32, recorded: &str, claim: IdentityClaim) -> Result<bool> {
    Ok(identity_still_held(&observe_process(pid)?, recorded, claim))
}

#[cfg(target_os = "linux")]
fn observe_process(pid: u32) -> Result<ObservedProcess> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ObservedProcess::Absent);
        }
        Err(error) => {
            return Err(invalid_stack_state(format!(
                "could not read process identity for pid {pid}: {error}"
            )));
        }
    };
    let delimiter = stat.rfind(')').ok_or_else(|| {
        invalid_stack_state(format!(
            "process identity for pid {pid} has no command delimiter"
        ))
    })?;
    let fields = stat[delimiter + 1..].split_whitespace().collect::<Vec<_>>();
    let is_zombie = fields.first() == Some(&"Z");
    let start_ticks = fields.get(19).copied().ok_or_else(|| {
        invalid_stack_state(format!("process identity for pid {pid} is truncated"))
    })?;
    start_ticks.parse::<u64>().map_err(|error| {
        invalid_stack_state(format!(
            "process identity for pid {pid} is invalid: {error}"
        ))
    })?;
    let identity = format!("linux-starttime:{start_ticks}");
    // A zombie keeps its `starttime`, so its identity is still comparable here
    // even though it is no longer running.
    Ok(if is_zombie {
        ObservedProcess::Zombie(Some(identity))
    } else {
        ObservedProcess::Live(identity)
    })
}

/// Whether a `libproc` failure reports that the pid has no live process.
///
/// `pidinfo` surfaces its failure as an already-formatted string, shaped
/// `return code = 0, errno = 3, message = 'No such process'`. The numeric errno is
/// the only stable field to match on: the message comes from `strerror` and the
/// return code varies between calls.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn libproc_error_is_no_such_process(error: &str) -> bool {
    let Some((_, rest)) = error.split_once("errno = ") else {
        return false;
    };
    let end = rest
        .find(|character: char| !character.is_ascii_digit() && character != '-')
        .unwrap_or(rest.len());
    rest[..end]
        .parse::<i32>()
        .is_ok_and(|errno| errno == nix::errno::Errno::ESRCH as i32)
}

#[cfg(target_os = "macos")]
fn observe_process(pid: u32) -> Result<ObservedProcess> {
    let pid = i32::try_from(pid)
        .map_err(|_| invalid_stack_state("process identifier exceeds the macOS pid range"))?;
    let info = match libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid, 0) {
        Ok(info) => info,
        Err(error) => {
            // Only ESRCH from `pidinfo` itself proves no *live* process is behind
            // the pid. Given that, `kill(pid, None)` tells the two remaining
            // states apart: an unreaped zombie is still signalable, because the
            // pid stays allocated until it is waited on, while a pid with nothing
            // behind it answers ESRCH. That is the same distinction the Linux `Z`
            // branch makes.
            //
            // Any other `pidinfo` failure leaves the process state unknown, and a
            // live same-user process is signalable, so reporting a zombie there
            // would record a running workload as exited. Those stay fatal.
            if !libproc_error_is_no_such_process(&error) {
                return Err(invalid_stack_state(format!(
                    "could not read process identity for pid {pid}: {error}"
                )));
            }
            return match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
                // `pidinfo` cannot see a zombie on macOS, so its start identity
                // is unavailable and the pid alone is all that survives.
                Ok(()) => Ok(ObservedProcess::Zombie(None)),
                Err(nix::errno::Errno::ESRCH) => Ok(ObservedProcess::Absent),
                Err(_) => Err(invalid_stack_state(format!(
                    "could not read process identity for pid {pid}: {error}"
                ))),
            };
        }
    };
    Ok(ObservedProcess::Live(format!(
        "macos-starttime:{}:{}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    )))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn observe_process(pid: u32) -> Result<ObservedProcess> {
    Err(invalid_stack_state(format!(
        "verified process identity is unsupported on this platform for pid {pid}"
    )))
}

fn process_start_identity(pid: u32) -> Result<String> {
    observed_process_start_identity(pid)?.ok_or_else(|| {
        invalid_stack_state(format!(
            "process {pid} is unavailable for identity verification"
        ))
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PersistedSupervisorObservation {
    NotRegistered,
    LiveExact,
    IdentityChanged { pid: u32, group: i32 },
    AlreadyGone { pid: u32, group: i32 },
}

fn observe_persisted_supervisor(
    process: &PersistedProcessState,
) -> Result<PersistedSupervisorObservation> {
    let Some(pid) = process.supervisor_pid else {
        return Ok(PersistedSupervisorObservation::NotRegistered);
    };
    let start_identity = process
        .supervisor_start_identity
        .as_deref()
        .ok_or_else(|| {
            invalid_stack_state(format!(
                "binding {} has no supervisor identity",
                process.binding
            ))
        })?;
    let group = process.process_group_id.ok_or_else(|| {
        invalid_stack_state(format!("binding {} has no process group", process.binding))
    })?;
    match observed_process_start_identity(pid)? {
        Some(identity) if identity == start_identity => {
            Ok(PersistedSupervisorObservation::LiveExact)
        }
        Some(_) => Ok(PersistedSupervisorObservation::IdentityChanged { pid, group }),
        None => Ok(PersistedSupervisorObservation::AlreadyGone { pid, group }),
    }
}

fn verify_persisted_process_owner(process: &PersistedProcessState) -> Result<()> {
    match observe_persisted_supervisor(process)? {
        PersistedSupervisorObservation::LiveExact => Ok(()),
        PersistedSupervisorObservation::IdentityChanged { pid, group } => Err(invalid_stack_state(
            format!("process {pid} identity changed; refusing to signal process group {group}"),
        )),
        PersistedSupervisorObservation::AlreadyGone { pid, group } => {
            Err(invalid_stack_state(format!(
                "process {pid} identity is unavailable; ownership of process group {group} cannot be proven, so it was not signalled"
            )))
        }
        PersistedSupervisorObservation::NotRegistered => Err(invalid_stack_state(format!(
            "binding {} has no registered supervisor",
            process.binding
        ))),
    }
}

fn status_with_liveness(mut state: PersistedStackState) -> Result<StackStatus> {
    let processes = state
        .processes
        .iter()
        .map(|process| (process.binding.as_str(), process))
        .collect::<BTreeMap<_, _>>();
    for row in &mut state.status.bindings {
        let Some(process) = processes.get(row.binding.name.as_str()) else {
            row.health_state = BindingHealth::NotApplicable;
            row.pid = None;
            row.detail = None;
            continue;
        };
        row.pid = process.workload_pid.or(process.supervisor_pid);
        let Some(pid) = process.supervisor_pid else {
            row.health_state = BindingHealth::Starting;
            row.detail = None;
            continue;
        };
        match observed_process_start_identity(pid)? {
            Some(identity)
                if process.supervisor_start_identity.as_deref() == Some(identity.as_str()) =>
            {
                if let (Some(workload_pid), Some(workload_identity)) = (
                    process.workload_pid,
                    process.workload_start_identity.as_deref(),
                ) {
                    match observed_process_start_identity(workload_pid)? {
                        Some(identity) if identity == workload_identity => {
                            row.health_state = BindingHealth::Healthy;
                            row.detail = None;
                        }
                        Some(_) => {
                            row.health_state = BindingHealth::Unhealthy;
                            row.detail = Some(
                                "workload identity mismatch; supervisor retained for cleanup"
                                    .to_owned(),
                            );
                        }
                        None => {
                            row.health_state = BindingHealth::Unhealthy;
                            row.detail = Some(
                                "workload is no longer running; supervisor retained for cleanup"
                                    .to_owned(),
                            );
                        }
                    }
                } else {
                    row.health_state = BindingHealth::Starting;
                    row.detail = None;
                }
            }
            Some(_) => {
                row.health_state = BindingHealth::Unhealthy;
                row.detail =
                    Some("process identity mismatch; refusing lifecycle signals".to_owned());
            }
            None => {
                row.health_state = BindingHealth::Unhealthy;
                row.detail = Some("recorded process is no longer running".to_owned());
            }
        }
    }
    Ok(state.status)
}

#[cfg(unix)]
fn signal_process_group(process_group_id: i32, signal: nix::sys::signal::Signal) -> Result<()> {
    match nix::sys::signal::killpg(nix::unistd::Pid::from_raw(process_group_id), signal) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
        Err(error) => Err(invalid_stack_state(format!(
            "could not signal verified process group {process_group_id}: {error}"
        ))),
    }
}

#[cfg(unix)]
fn process_group_is_alive(process_group_id: i32) -> Result<bool> {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(-process_group_id), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => Ok(true),
        Err(nix::errno::Errno::ESRCH) => Ok(false),
        Err(error) => Err(invalid_stack_state(format!(
            "could not inspect verified process group {process_group_id}: {error}"
        ))),
    }
}

#[cfg(not(unix))]
fn signal_process_group(process_group_id: i32, _signal: ()) -> Result<()> {
    Err(invalid_stack_state(format!(
        "process-group signalling is unsupported for {process_group_id} on this platform"
    )))
}

#[cfg(not(unix))]
fn process_group_is_alive(process_group_id: i32) -> Result<bool> {
    Err(invalid_stack_state(format!(
        "process-group inspection is unsupported for {process_group_id} on this platform"
    )))
}

const UNSUPERVISED_GROUP_REAP_GRACE: Duration = Duration::from_millis(100);

fn owned_native_group_authority(
    process: &PersistedProcessState,
) -> Result<Option<(i32, u32, String)>> {
    let Some(native) = process.native_control.as_ref() else {
        return Ok(None);
    };
    if native.phase == PersistedNativePhase::RestartGated {
        let group = i32::try_from(
            native
                .replacement_pid
                .ok_or_else(|| invalid_stack_state("Native replacement pid is absent"))?,
        )
        .map_err(|_| invalid_stack_state("Native replacement pid exceeds platform range"))?;
        let guard_pid = native
            .replacement_group_guard_pid
            .ok_or_else(|| invalid_stack_state("Native replacement group guard pid is absent"))?;
        let guard_identity = native
            .replacement_group_guard_start_identity
            .clone()
            .ok_or_else(|| {
                invalid_stack_state("Native replacement group guard identity is absent")
            })?;
        return Ok(Some((group, guard_pid, guard_identity)));
    }
    let Some(workload_pid) = process.workload_pid else {
        return Ok(None);
    };
    let group = i32::try_from(workload_pid)
        .map_err(|_| invalid_stack_state("Native workload pid exceeds platform range"))?;
    Ok(Some((
        group,
        native.group_guard_pid,
        native.group_guard_start_identity.clone(),
    )))
}

fn owned_descendant_group_is_alive(process: &PersistedProcessState) -> Result<bool> {
    if let Some(group) = process.process_group_id
        && process_group_is_alive(group)?
    {
        return Ok(true);
    }
    if let Some((group, _, _)) = owned_native_group_authority(process)?
        && process_group_is_alive(group)?
    {
        return Ok(true);
    }
    Ok(false)
}

fn remove_exact_journaled_native_endpoint(
    path: &Path,
    native: &PersistedNativeControl,
) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let endpoint = parent.join(&native.endpoint_name);
    match fs::symlink_metadata(&endpoint) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(invalid_stack_state(format!(
            "could not inspect durable Native endpoint {}: {error}",
            endpoint.display()
        ))),
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if metadata.dev() != native.socket_device || metadata.ino() != native.socket_inode {
                    return Ok(());
                }
                match fs::remove_file(&endpoint) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(invalid_stack_state(format!(
                        "could not remove exact Native endpoint {}: {error}",
                        endpoint.display()
                    ))),
                }
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
                Ok(())
            }
        }
    }
}

async fn reap_unsupervised_owned_descendants(
    path: &Path,
    state: &PersistedStackState,
) -> Result<()> {
    for process in &state.processes {
        reap_unsupervised_process_descendants(path, process).await?;
    }
    Ok(())
}

async fn reap_unsupervised_process_descendants(
    path: &Path,
    process: &PersistedProcessState,
) -> Result<()> {
    let Some((group, guard_pid, guard_identity)) = owned_native_group_authority(process)? else {
        if let Some(group) = process.process_group_id
            && process_group_is_alive(group)?
        {
            let pid = process.supervisor_pid.unwrap_or(0);
            return Err(invalid_stack_state(format!(
                "process {pid} identity is unavailable; ownership of process group {group} cannot be proven, so it was not signalled"
            )));
        }
        return Ok(());
    };
    match observed_process_start_identity(guard_pid)? {
        Some(observed) if observed == guard_identity => {
            #[cfg(unix)]
            {
                signal_process_group(group, nix::sys::signal::Signal::SIGTERM)?;
                tokio::time::sleep(UNSUPERVISED_GROUP_REAP_GRACE).await;
                match observed_process_start_identity(guard_pid)? {
                    Some(observed) if observed == guard_identity => {
                        signal_process_group(group, nix::sys::signal::Signal::SIGKILL)?;
                    }
                    Some(_) => {
                        return Err(invalid_stack_state(
                            "Native group guard identity changed before process-group signal",
                        ));
                    }
                    None => {}
                }
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while process_group_is_alive(group)? {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(invalid_stack_state(format!(
                            "owned process group {group} remained after verified unsupervised cleanup"
                        )));
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
            #[cfg(not(unix))]
            {
                let _ = group;
                return Err(invalid_stack_state(format!(
                    "process-group signalling is unsupported for {group} on this platform"
                )));
            }
        }
        Some(_) => {
            return Err(invalid_stack_state(
                "Native group guard identity changed before process-group signal",
            ));
        }
        None => {
            if process_group_is_alive(group)? {
                return Err(invalid_stack_state(format!(
                    "Native group guard {guard_pid} identity is unavailable; ownership of process group {group} cannot be proven, so it was not signalled"
                )));
            }
        }
    }
    if let Some(native) = process.native_control.as_ref() {
        remove_exact_journaled_native_endpoint(path, native)?;
    }
    Ok(())
}

async fn stop_persisted_processes(path: &Path, state: &PersistedStackState) -> Result<()> {
    let mut live = Vec::new();
    for process in &state.processes {
        match observe_persisted_supervisor(process)? {
            PersistedSupervisorObservation::LiveExact => live.push(process),
            PersistedSupervisorObservation::IdentityChanged { pid, group } => {
                return Err(invalid_stack_state(format!(
                    "process {pid} identity changed; refusing to signal process group {group}"
                )));
            }
            PersistedSupervisorObservation::AlreadyGone { .. } => {
                // Recovery/cleanup of an already-dead supervisor must not use
                // live-process signaling. Reap leftover owned descendants only
                // with journaled group-guard / start-identity authority.
                reap_unsupervised_process_descendants(path, process).await?;
            }
            PersistedSupervisorObservation::NotRegistered => {
                return Err(invalid_stack_state(format!(
                    "binding {} has no registered supervisor",
                    process.binding
                )));
            }
        }
    }
    if live.is_empty() {
        return Ok(());
    }
    let live_state = PersistedStackState {
        processes: live.into_iter().cloned().collect(),
        ..state.clone()
    };
    let state = &live_state;
    #[cfg(unix)]
    {
        for process in &state.processes {
            let pid = process.supervisor_pid.expect("validated supervisor pid");
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(
                    i32::try_from(pid).map_err(|_| {
                        invalid_stack_state("supervisor pid exceeds platform range")
                    })?,
                ),
                nix::sys::signal::Signal::SIGTERM,
            )
            .map_err(|error| {
                invalid_stack_state(format!(
                    "could not signal verified supervisor {pid}: {error}"
                ))
            })?;
        }
        let supervisor_grace = if state
            .processes
            .iter()
            .any(|process| process.native_control.is_some())
        {
            NATIVE_SUPERVISOR_SHUTDOWN_GRACE
        } else {
            STACK_SHUTDOWN_GRACE
        };
        let graceful_deadline = tokio::time::Instant::now() + supervisor_grace;
        loop {
            let mut any_verified_alive = false;
            for process in &state.processes {
                let pid = process.supervisor_pid.expect("validated supervisor pid");
                match observed_process_start_identity(pid)? {
                    Some(observed)
                        if Some(observed.as_str())
                            == process.supervisor_start_identity.as_deref() =>
                    {
                        any_verified_alive = true;
                    }
                    Some(_) => {
                        return Err(invalid_stack_state(format!(
                            "process {pid} identity changed during graceful shutdown"
                        )));
                    }
                    None => {}
                }
            }
            if !any_verified_alive || tokio::time::Instant::now() >= graceful_deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        for process in &state.processes {
            let pid = process.supervisor_pid.expect("validated supervisor pid");
            let expected = process
                .supervisor_start_identity
                .as_deref()
                .expect("validated supervisor identity");
            match observed_process_start_identity(pid)? {
                Some(observed) if observed == expected => {
                    signal_process_group(
                        process.process_group_id.expect("validated process group"),
                        nix::sys::signal::Signal::SIGKILL,
                    )?;
                }
                None if process.native_control.is_some() => {}
                Some(_) => {
                    return Err(invalid_stack_state(format!(
                        "process {pid} identity changed during Native shutdown"
                    )));
                }
                None => {
                    return Err(invalid_stack_state(format!(
                        "process {pid} disappeared before forced cleanup could be verified"
                    )));
                }
            }
        }
        let kill_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let mut still_running = false;
            for process in &state.processes {
                let observed = observed_process_start_identity(
                    process.supervisor_pid.expect("validated supervisor pid"),
                )?;
                match observed.as_deref() {
                    Some(identity)
                        if Some(identity) == process.supervisor_start_identity.as_deref()
                            && process_group_is_alive(
                                process.process_group_id.expect("validated process group"),
                            )? =>
                    {
                        still_running = true;
                        break;
                    }
                    Some(_) => {
                        return Err(invalid_stack_state(
                            "supervisor identity changed while waiting for shutdown",
                        ));
                    }
                    None => {}
                }
            }
            if !still_running {
                return Ok(());
            }
            if tokio::time::Instant::now() >= kill_deadline {
                return Err(invalid_stack_state(
                    "verified stack processes remained after SIGKILL; state was retained",
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = state;
        Err(invalid_stack_state(
            "verified stack shutdown is unsupported on this platform",
        ))
    }
}

fn resolved_environment_assignments(
    manifest: &WorkspaceConfig,
    attachments: &AttachmentPlan,
    environment: &StackEnvironment,
    write_escalation: bool,
) -> Vec<EnvAssignment> {
    environment
        .layers
        .iter()
        .map(|(name, layer)| {
            let generated = attachments.generated.contains_key(name)
                || manifest
                    .secrets
                    .generated_stable
                    .iter()
                    .any(|generated| generated == name);
            let manifest_override = manifest.secrets.overrides.contains_key(name);
            EnvAssignment {
                name: name.clone(),
                layer: match *layer {
                    LAYER_BASE => EnvLayer::Base,
                    LAYER_ISOLATION => EnvLayer::Isolation,
                    _ => EnvLayer::Attachment,
                },
                source: if name == "DATABASE_URL" {
                    if write_escalation {
                        TOOLING_APP_ROLE_DESCRIPTOR.to_owned()
                    } else {
                        format!("preprod:/repobox:{TOOLING_READ_ONLY_DATABASE_URL}")
                    }
                } else if generated {
                    "generated_stable".to_owned()
                } else if manifest_override {
                    "manifest_override".to_owned()
                } else if *layer == LAYER_BASE {
                    environment
                        .base_sources
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| (*layer).to_owned())
                } else {
                    (*layer).to_owned()
                },
                build_arg: environment.build_args.contains_key(name),
                secret: *layer == LAYER_BASE || generated || manifest_override,
            }
        })
        .collect()
}

fn prepare_stack_attachments(
    context: &WorkspaceContext,
    table: &BindingTable,
    dry_run: bool,
) -> Result<(AttachmentPlan, Option<GeneratedServiceConfigPlan>)> {
    let mut attachments = expand_templates(table)?;
    let service_config_member = context.config.members.iter().find(|member| {
        context
            .workspace_root
            .join(&member.path)
            .join(SERVICE_CONFIG_SOURCE_FILE)
            .exists()
    });
    let Some(member) = service_config_member else {
        return Ok((attachments, None));
    };
    let source = context
        .workspace_root
        .join(&member.path)
        .join(SERVICE_CONFIG_SOURCE_FILE);
    let state_root = context
        .paths
        .workspace_state(context.config.workspace.id, &table.environment);
    let target_dir = state_root.join("generated-config");
    let plan = prepare_service_config(
        table,
        &mut attachments,
        &source,
        &state_root,
        &target_dir,
        dry_run,
    )?;
    Ok((attachments, Some(plan)))
}

/// Fold the frontend bundle into the backend one.
///
/// The result is the single environment every local process receives, so a name
/// the two sides disagree on cannot just be merged: last write would hand one
/// side the other's credential. A name listed in `secrets.bundle_divergence`
/// keeps the backend copy in the shared bundle and carries the frontend copy
/// out separately, for the declared member alone. Every other disagreement
/// still fails closed.
fn merge_side_bundles(
    backend: BTreeMap<String, String>,
    frontend: BTreeMap<String, String>,
    divergence: &BTreeMap<String, String>,
) -> Result<(BTreeMap<String, String>, DivergentBundle)> {
    let mut base = backend;
    let mut divergent = BTreeMap::new();
    for (name, value) in frontend {
        let Some(previous) = base.insert(name.clone(), value.clone()) else {
            continue;
        };
        if previous == value {
            continue;
        }
        let Some(member) = divergence.get(&name) else {
            return Err(StackErrorCode::SecretBundleFailed.error(format!(
                "backend and frontend secret bundles disagree on `{name}`"
            )));
        };
        base.insert(name.clone(), previous);
        divergent.insert(name, (member.clone(), value));
    }
    Ok((base, divergent))
}

async fn materialize_stack_bundles(
    manifest: &WorkspaceConfig,
    write_escalation: bool,
    cancellation: &OperationCancellation,
) -> Result<(
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    Option<BTreeMap<String, String>>,
    DivergentBundle,
)> {
    let base_environment = &manifest.data.base_environment;
    let (backend_bundle, backend_provenance, frontend_bundle) = match manifest.secrets.source {
        SecretSource::Infisical => {
            let (backend, provenance, _) = materialize_ordered_infisical(
                &InfisicalSource,
                base_environment,
                manifest.secrets.paths.backend.descriptors(),
                cancellation,
            )
            .await?;
            let frontend = materialize_bundle_cancellable(
                &InfisicalSource,
                base_environment,
                &manifest.secrets.paths.frontend,
                cancellation,
            )
            .await?
            .0;
            (backend, provenance, frontend)
        }
        SecretSource::Railway => {
            let backend = materialize_bundle_cancellable(
                &RailwaySource::new("api"),
                base_environment,
                "",
                cancellation,
            )
            .await?
            .0;
            let provenance = backend
                .keys()
                .map(|name| (name.clone(), "railway:api".to_owned()))
                .collect();
            let frontend = materialize_bundle_cancellable(
                &RailwaySource::new("web"),
                base_environment,
                "",
                cancellation,
            )
            .await?
            .0;
            (backend, provenance, frontend)
        }
    };
    // The shared bundle is what every local process receives, so a name the two
    // sides disagree on cannot simply be merged: last write would hand one side
    // the other's credential. Names listed in `secrets.bundle_divergence` keep
    // the backend copy here and carry the frontend copy separately, to be
    // applied to exactly the declared member. Everything else still fails
    // closed.
    let (base_bundle, divergent) = merge_side_bundles(
        backend_bundle,
        frontend_bundle,
        &manifest.secrets.bundle_divergence,
    )?;
    // The shared-database proof and D4 master key are provisioned at this
    // exact Infisical location independently of the application's L1 source.
    let tooling_bundle = materialize_bundle_cancellable(
        &InfisicalSource,
        "preprod",
        crate::secrets::TOOLING_BUNDLE_PATH,
        cancellation,
    )
    .await?
    .0;
    let app_role_bundle = if write_escalation {
        Some(
            materialize_bundle_cancellable(
                &SharedAppRoleInfisicalSource,
                "preprod",
                crate::secrets::TOOLING_BUNDLE_PATH,
                cancellation,
            )
            .await?
            .0,
        )
    } else {
        None
    };
    Ok((
        base_bundle,
        backend_provenance,
        tooling_bundle,
        app_role_bundle,
        divergent,
    ))
}

fn cached_workspace_master_key(
    context: &WorkspaceContext,
    tooling_bundle: &BTreeMap<String, String>,
    no_input: bool,
) -> Result<Option<String>> {
    if tooling_bundle
        .get(WORKSPACE_MASTER_KEY)
        .is_some_and(|value| !value.is_empty())
    {
        return Ok(None);
    }
    let store = CredentialStore::new(context.paths.credentials_file());
    match store.workspace_master_key(context.config.workspace.id, no_input) {
        Ok(master) => Ok(Some(master)),
        Err(error) if error.code == "workspace_master_key_missing" => Ok(None),
        Err(error) => Err(error),
    }
}

fn cache_provisioned_workspace_master_key(
    context: &WorkspaceContext,
    tooling_bundle: &BTreeMap<String, String>,
) -> Result<()> {
    let Some(master) = tooling_bundle
        .get(WORKSPACE_MASTER_KEY)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    CredentialStore::new(context.paths.credentials_file())
        .store_workspace_master_key(context.config.workspace.id, master)?;
    Ok(())
}

fn local_exec_recipes(
    context: &WorkspaceContext,
    table: &BindingTable,
) -> Result<Vec<(String, PathBuf, Vec<String>)>> {
    let bindings_by_name = table
        .bindings
        .iter()
        .map(|binding| (binding.wire.name.as_str(), binding))
        .collect::<BTreeMap<_, _>>();
    let members = context
        .config
        .members
        .iter()
        .map(|member| (member.name.as_str(), member))
        .collect::<BTreeMap<_, _>>();
    let mut recipes = Vec::new();
    for resolved in table.bindings.iter().filter(|binding| {
        binding.wire.kind == BindingKind::Code
            && binding.wire.mode == BindingMode::Local
            && table.reachability.contains(&binding.wire.name)
    }) {
        let config = context
            .config
            .bindings
            .get(&resolved.wire.name)
            .expect("resolved code binding came from the manifest");
        let recipe = config.local.as_ref().ok_or_else(|| {
            StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "local binding `{}` has no local exec recipe",
                resolved.wire.name
            ))
        })?;
        let member = members.get(config.member.as_str()).ok_or_else(|| {
            StackErrorCode::WorkspaceManifestInvalid.error(format!(
                "binding `{}` references unknown member `{}`",
                resolved.wire.name, config.member
            ))
        })?;
        let argv = recipe
            .exec
            .iter()
            .map(|argument| {
                expand_template_value(
                    argument,
                    resolved,
                    &bindings_by_name,
                    &table.isolation.namespace,
                    "local.exec",
                )
                .map(|expanded| expanded.value)
            })
            .collect::<Result<Vec<_>>>()?;
        recipes.push((
            resolved.wire.name.clone(),
            context.workspace_root.join(&member.path),
            argv,
        ));
    }
    Ok(recipes)
}

fn is_migration_command(argv: &[String]) -> bool {
    let basenames = argv
        .iter()
        .map(|argument| {
            let normalized = argument.to_ascii_lowercase();
            Path::new(&normalized)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&normalized)
                .to_owned()
        })
        .collect::<Vec<_>>();
    let direct = basenames
        .iter()
        .any(|name| matches!(name.as_str(), "alembic" | "migrate.py" | "django-admin"))
        || basenames.first().is_some_and(|name| name == "migrate")
        || basenames
            .windows(2)
            .any(|pair| pair[0] == "manage.py" && pair[1] == "migrate");
    let package_script = basenames.windows(3).any(|parts| {
        matches!(parts[0].as_str(), "npm" | "bun" | "pnpm" | "yarn")
            && parts[1] == "run"
            && parts[2].contains("migrat")
    });
    let shell_script = basenames.iter().enumerate().any(|(index, name)| {
        matches!(name.as_str(), "sh" | "bash" | "zsh")
            && argv[index + 1..].windows(2).any(|parts| {
                let option = &parts[0];
                (option == "--command" || (option.starts_with('-') && option[1..].contains('c')))
                    && is_migration_command(
                        &parts[1]
                            .split_whitespace()
                            .map(str::to_owned)
                            .collect::<Vec<_>>(),
                    )
            })
    });
    direct || package_script || shell_script
}

fn reject_shared_migration(table: &BindingTable, argv: &[String]) -> Result<()> {
    let shared_postgres = table.bindings.iter().any(|binding| {
        binding.wire.name == "postgres"
            && table.reachability.contains("postgres")
            && binding.wire.mode == BindingMode::Shared
    });
    if shared_postgres && is_migration_command(argv) {
        return Err(StackErrorCode::MigrationAgainstSharedDataRefused
            .error("stack exec refused a migration-shaped command while postgres is shared"));
    }
    Ok(())
}

fn local_git_directory(repository: &Path) -> Result<PathBuf> {
    let dot_git = repository
        .ancestors()
        .map(|ancestor| ancestor.join(".git"))
        .find(|candidate| candidate.exists())
        .ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "git_metadata_unavailable",
                "could not find local .git metadata without invoking Git",
            )
            .with_suggestion("Pass `--environment NAME` for an offline dry-run.")
        })?;
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    let pointer = fs::read_to_string(&dot_git).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Usage,
            "git_metadata_unavailable",
            format!(
                "could not read local Git metadata at {}: {error}",
                dot_git.display()
            ),
        )
        .with_suggestion("Pass `--environment NAME` for an offline dry-run.")
    })?;
    let path = pointer
        .trim()
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "git_metadata_unavailable",
                "the local .git file does not contain a gitdir pointer",
            )
            .with_suggestion("Pass `--environment NAME` for an offline dry-run.")
        })?;
    let path = PathBuf::from(path);
    Ok(if path.is_absolute() {
        path
    } else {
        dot_git
            .parent()
            .expect("a .git path always has a parent")
            .join(path)
    })
}

fn offline_current_environment(repository: &Path) -> Result<String> {
    let head_path = local_git_directory(repository)?.join("HEAD");
    let head = fs::read_to_string(&head_path).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Usage,
            "git_metadata_unavailable",
            format!(
                "could not read local Git HEAD at {}: {error}",
                head_path.display()
            ),
        )
        .with_suggestion("Pass `--environment NAME` for an offline dry-run.")
    })?;
    let head = head.trim();
    if let Some(branch) = head
        .strip_prefix("ref: refs/heads/")
        .filter(|branch| !branch.is_empty())
    {
        validate_environment_name(branch)?;
        return Ok(branch.to_owned());
    }
    if head.len() >= 12 && head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let environment = format!("detached-{}", &head[..12]);
        validate_environment_name(&environment)?;
        return Ok(environment);
    }
    Err(RepoboxError::new(
        ErrorKind::Usage,
        "detached_environment_requires_name",
        "an offline dry-run found malformed or unsupported detached HEAD metadata",
    )
    .with_suggestion("Pass `--environment NAME` for an offline dry-run."))
}

pub(crate) async fn selected_environment(
    repository: &Path,
    explicit: Option<&str>,
    offline: bool,
) -> Result<String> {
    match explicit {
        Some(environment) => {
            validate_environment_name(environment)?;
            Ok(environment.to_owned())
        }
        None if offline => offline_current_environment(repository),
        None => crate::git::current_environment(repository).await,
    }
}

fn postgres_is_shared(table: &BindingTable) -> bool {
    table.bindings.iter().any(|binding| {
        binding.wire.name == "postgres"
            && table.reachability.contains("postgres")
            && binding.wire.mode == BindingMode::Shared
    })
}

fn validate_write_escalation_mode(table: &BindingTable, requested: bool) -> Result<()> {
    if requested && !postgres_is_shared(table) {
        return Err(StackErrorCode::WriteEscalationInvalidMode
            .error("--write is available only when postgres resolves to shared mode"));
    }
    Ok(())
}

fn affirmative_response(response: &str) -> bool {
    matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn require_write_escalation_approval(cli: &Cli, requested: bool) -> Result<()> {
    if !requested || cli.dry_run || cli.yes {
        return Ok(());
    }
    if cli.no_input || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(StackErrorCode::WriteEscalationRequiresApproval.error(
            "shared-data write escalation requires explicit approval before credentials are fetched",
        ));
    }

    eprint!("Grant shared Postgres app-role access for this invocation? [y/N] ");
    io::stderr().flush()?;
    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    if affirmative_response(&response) {
        Ok(())
    } else {
        Err(StackErrorCode::WriteEscalationRequiresApproval
            .error("shared-data write escalation was declined before credentials were fetched"))
    }
}

/// The narrow, Xata-only dependencies used by the remote stack registry.
///
/// `app` constructs this bundle only after it has validated the configured
/// provider and resolved any prune approval, keeping every local stack path
/// free of credential-store and control-plane activity.
pub(crate) struct RemoteStackDependencies<'a> {
    /// The identity anchor every sandbox stamp on these targets was written
    /// with: `workspace.id` when the coordinates came from a workspace
    /// manifest, and `project.id` when they came from a legacy `.repobox.yml`.
    /// The reap gate compares it against `StampIdentity::project_id`, so it has
    /// to be read from the same file the stamps are.
    pub project_id: Uuid,
    pub repository: &'a Path,
    pub paths: &'a RepoboxPaths,
    pub provider: &'a dyn DatabaseProvider,
    pub stamp_runner: &'a dyn StampRunner,
    pub targets: Vec<RemoteStackTarget>,
    /// Whether a Modal credential is resolvable for this run, as
    /// [`crate::remote_credentials::modal_credentials_present`] decides it.
    /// Resolved once by the caller and carried, so every half of one command
    /// reports the same posture and a test can pin one without touching the
    /// process environment.
    pub modal: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct RemoteStackTarget {
    pub organization: String,
    pub database: String,
    pub base_branches: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
struct RemoteBranchRow {
    organization: String,
    database: String,
    name: String,
    branch_id: String,
    created_at: chrono::DateTime<chrono::Utc>,
    observed_at: chrono::DateTime<chrono::Utc>,
    age_seconds: i64,
    namespace: Option<String>,
    repobox_identity_verified: bool,
    reason: String,
    selected: bool,
}

#[derive(Clone, Debug)]
struct PruneCandidate {
    observed: ObservedBranch,
    row: RemoteBranchRow,
}

struct PruneSelection {
    rows: Vec<RemoteBranchRow>,
    candidates: Vec<PruneCandidate>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PruneProgress {
    deleted: usize,
    reconciled_absent: usize,
}

impl std::ops::AddAssign for PruneProgress {
    fn add_assign(&mut self, other: Self) {
        self.deleted += other.deleted;
        self.reconciled_absent += other.reconciled_absent;
    }
}

struct ValidatedObservedBranch {
    observed: ObservedBranch,
    age_seconds: i64,
    eligible_age: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PrunePhase {
    Selected,
    Deleting,
    Deleted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PruneCheckpoint {
    phase: PrunePhase,
    branch_id: String,
    branch: String,
    created_at: chrono::DateTime<chrono::Utc>,
    observed_at: chrono::DateTime<chrono::Utc>,
    reason: String,
}

/// Dispatch an already-approved Xata remote registry command.
pub(crate) async fn dispatch_remote(
    cli: &Cli,
    output: &Output,
    command: StackCommand,
    cancellation: &OperationCancellation,
    dependencies: RemoteStackDependencies<'_>,
) -> Result<()> {
    match command {
        StackCommand::List(args) if args.remote => {
            let mut rows = Vec::new();
            for target in &dependencies.targets {
                rows.extend(
                    inspect_remote_branches(
                        &dependencies,
                        &target.organization,
                        &target.database,
                        &target.base_branches,
                        None,
                        cancellation,
                    )
                    .await?,
                );
            }
            // The Xata credential loaded, so this surface is reported per
            // provider with Xata reachable; the Modal half answers from this
            // machine's own records and is reported skipped by name when no
            // Modal credential could be resolved to claim it with.
            let modal = dependencies.modal;
            output.data(
                "stack list",
                &serde_json::json!({
                    "branches": rows,
                    "namespace": "rbx-",
                    "provider": "xata",
                    "targets": dependencies.targets,
                    "hosted": hosted_listing(dependencies.paths, modal),
                    "providers": reachable_providers(modal, true),
                    "skipped_providers": skipped_providers(modal, true),
                }),
            )
        }
        StackCommand::Prune(args) => {
            let ttl = parse_prune_ttl(args.older_than.as_deref())?;
            // The hosted union (ADR 0001 §9). Local, machine-wide, and first:
            // everything below this line talks to a control plane that may be
            // slow or down, and the sandbox this reap is chasing bills by the
            // hour. The Xata half is untouched by it.
            //
            // It is skipped only when no Modal credential is resolvable at all,
            // and skipping there reaps nothing that would otherwise have been
            // reaped: the sidecar would fail to authenticate every terminate,
            // and an unproven terminate keeps its record and its lock. Naming
            // the variables beats a report full of `unproven` notes. The skip
            // is on the hosted half alone — the Xata half below selects from
            // exactly the same `--older-than` and the same targets either way.
            let modal = dependencies.modal;
            let hosted = if modal {
                serde_json::to_value(
                    drive_hosted_reap(cli, output, dependencies.paths, ttl, cancellation).await?,
                )
                .map_err(hosted_report_encode_failed)?
            } else {
                serde_json::Value::Null
            };
            let mut selections = Vec::new();
            let mut progress = PruneProgress::default();
            for target in &dependencies.targets {
                if !cli.dry_run {
                    let store = JobStore::new(dependencies.paths.jobs(dependencies.project_id));
                    let scope = prune_scope(&target.organization, &target.database);
                    if let Some(job) = resumable_prune_job(&store, dependencies.project_id, &scope)?
                    {
                        progress += resume_prune_job(
                            output,
                            &dependencies,
                            target,
                            ttl,
                            &store,
                            job,
                            cancellation,
                        )
                        .await?;
                    }
                }
                selections.push((
                    target.clone(),
                    select_prune_candidates(
                        &dependencies,
                        &target.organization,
                        &target.database,
                        &target.base_branches,
                        ttl,
                        cancellation,
                    )
                    .await?,
                ));
            }
            if cli.dry_run {
                let rows = selections
                    .into_iter()
                    .flat_map(|(_, selection)| selection.rows)
                    .collect::<Vec<_>>();
                return output.data(
                    "stack prune",
                    &serde_json::json!({
                        "dry_run": true,
                        "provider": "xata",
                        "targets": dependencies.targets,
                        "branches": rows,
                        "delete_calls": 0,
                        "hosted": hosted,
                        "providers": reachable_providers(modal, true),
                        "skipped_providers": skipped_providers(modal, true),
                    }),
                );
            }
            for (target, selection) in selections {
                for row in &selection.rows {
                    if !row.selected {
                        output.stream("prune_rejected", row)?;
                    }
                }
                progress += prune_candidates(
                    output,
                    &dependencies,
                    &target.organization,
                    &target.database,
                    &target.base_branches,
                    ttl,
                    selection.candidates,
                    cancellation,
                )
                .await?;
            }
            output.mutation(
                "stack prune",
                &serde_json::json!({
                    "provider": "xata",
                    "deleted": progress.deleted,
                    "reconciled_absent": progress.reconciled_absent,
                    "targets": dependencies.targets,
                    "hosted": hosted,
                    "providers": reachable_providers(modal, true),
                    "skipped_providers": skipped_providers(modal, true),
                }),
                "expired, identity-verified Xata sandbox branches were pruned",
                Some("No automatic restore is available for deleted provider branches.".to_owned()),
                Some("Prune is irreversible; recreate an environment from its source branch if needed.".to_owned()),
            )
        }
        _ => Err(StackErrorCode::ProviderOperationUnsupported
            .error("remote registry dispatch received an unsupported stack command")),
    }
}

/// The hosted read surface, as a `{sandboxes}` block.
///
/// `null` when this posture carries no Modal credential: the records are on
/// disk either way, but a listing that claimed to describe Modal without a
/// credential to reach Modal with would be describing only what this machine
/// happens to remember. `sandboxes` is itself `null` — never an empty list —
/// when the state tree could not be enumerated.
fn hosted_listing(paths: &RepoboxPaths, modal: bool) -> serde_json::Value {
    if !modal {
        return serde_json::Value::Null;
    }
    serde_json::json!({ "sandboxes": list_hosted_sandboxes(paths, chrono::Utc::now()) })
}

/// The provider tokens this run actually consulted, in a stable order.
fn reachable_providers(modal: bool, xata: bool) -> Vec<&'static str> {
    let mut providers = Vec::new();
    if modal {
        providers.push(MODAL);
    }
    if xata {
        providers.push(XATA);
    }
    providers
}

/// The surfaces this run did not consult, each naming what would have reached
/// it. Empty — never absent — when both providers answered.
fn skipped_providers(modal: bool, xata: bool) -> Vec<SkippedProvider> {
    let mut skipped = Vec::new();
    if !modal {
        skipped.push(SkippedProvider::modal());
    }
    if !xata {
        skipped.push(SkippedProvider::xata());
    }
    skipped
}

fn hosted_report_encode_failed(error: serde_json::Error) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "hosted_report_encode_failed",
        format!("the hosted reap report could not be encoded: {error}"),
    )
}

/// `stack list --remote` when the Xata credential is absent by name.
///
/// Issue #252: the two remote surfaces shared one credential gate, so a
/// Modal-only posture — the one the golden-dogfood teardown proof and the
/// runbook both prescribe — exited 4 with `xata_api_key_missing` and listed
/// nothing at all, including the hosted sandboxes it needed no Xata key to
/// list. The hosted half now answers on its own and the Xata half is reported
/// skipped by the variables that would have reached it. `skipped` says which
/// of the two the caller is reporting — an absent credential, or a registry
/// this checkout does not configure — because the reader's next move differs.
///
/// The key set mirrors the unified listing's exactly, with the Xata-side values
/// `null`: a reader diffing the two receipts should find the Xata half reported
/// as unknown, not a different shape. An absent key is not a `null`, so the
/// keys stay (ADR 0001 §9).
pub(crate) fn dispatch_modal_only_remote_list(
    output: &Output,
    paths: &RepoboxPaths,
    refusal: &RepoboxError,
    skipped: SkippedProvider,
) -> Result<()> {
    output.data(
        "stack list",
        &serde_json::json!({
            "branches": serde_json::Value::Null,
            "namespace": "rbx-",
            "provider": serde_json::Value::Null,
            "targets": serde_json::Value::Null,
            "xata_unavailable": refusal.code,
            "hosted": hosted_listing(paths, true),
            "providers": reachable_providers(true, false),
            "skipped_providers": vec![skipped],
        }),
    )
}

pub(crate) fn remote_xata_targets(
    config: &repobox_core::config::RepoboxConfig,
) -> Result<Vec<RemoteStackTarget>> {
    xata_targets(config.services.values().map(|service| &service.remote))
}

/// Group remote service descriptors into the Xata organization/database pairs
/// the registry walks.
///
/// A legacy project passes one descriptor per configured service; a workspace
/// manifest passes the single `state.postgres.branch` descriptor.
pub(crate) fn xata_targets<'a>(
    remotes: impl IntoIterator<Item = &'a repobox_core::config::RemoteServiceConfig>,
) -> Result<Vec<RemoteStackTarget>> {
    let mut grouped = BTreeMap::<(String, String), BTreeSet<String>>::new();
    for remote in remotes {
        let repobox_core::config::RemoteServiceConfig::Xata {
            organization,
            project,
            base_branch,
            ..
        } = remote
        else {
            return Err(StackErrorCode::ProviderOperationUnsupported.error(
                "stack remote listing and pruning require every database service to use Xata",
            ));
        };
        grouped
            .entry((organization.clone(), project.clone()))
            .or_default()
            .insert(base_branch.clone());
    }
    if grouped.is_empty() {
        return Err(StackErrorCode::ProviderOperationUnsupported
            .error("stack remote listing and pruning require an Xata remote service"));
    }
    Ok(grouped
        .into_iter()
        .map(
            |((organization, database), base_branches)| RemoteStackTarget {
                organization,
                database,
                base_branches: base_branches.into_iter().collect(),
            },
        )
        .collect())
}

/// Drive ADR 0001 §9's hosted TTL reap and stream its events.
///
/// The hosted half of `stack prune`. Additive to the Xata half in every
/// direction: its own events, its own key on the envelope, no shared state. The
/// two halves share only `--older-than`, `--dry-run`, and the confirmation gate.
///
/// It runs *before* the Xata half deliberately. This is local work — a state
/// walk plus a sidecar terminate — and it is the named backstop for a sandbox
/// that may be billing right now, so a slow or unreachable Xata control plane
/// must not be able to hold it up.
///
/// `--dry-run` reaches `plan_hosted_reap` and stops there. That is structural,
/// not a promise per branch: planning only reads, and every mutation lives
/// behind the `reap_hosted_records` call this function makes in one place.
async fn drive_hosted_reap(
    cli: &Cli,
    output: &Output,
    paths: &RepoboxPaths,
    older_than: chrono::Duration,
    cancellation: &OperationCancellation,
) -> Result<repobox_runtime_modal::HostedReapReport> {
    let mut report = plan_hosted_reap(paths, older_than, chrono::Utc::now());
    for plan in report.planned_rows() {
        output.stream(
            "hosted_reap_planned",
            &serde_json::json!({
                "sandbox_id": plan.sandbox_id,
                "reason": plan.reason.as_str(),
                "owned_xata": plan.owned_xata,
                "launch_id": plan.launch_id,
                "sandbox_name": plan.sandbox_name,
                "environment": plan.environment,
                "expires_at": plan.expires_at,
                "proven": plan.proven,
            }),
        )?;
    }
    if cli.dry_run {
        return Ok(report);
    }
    let mut stream = HostedReapStream {
        output,
        cancellation,
        failure: None,
    };
    report = reap_hosted_records(paths, report, &mut stream).await;
    match stream.failure {
        Some(failure) => Err(failure),
        None => Ok(report),
    }
}

/// Streams each reaped record the moment its outcome is known, and stops the
/// pass on cancellation.
///
/// The reap kills billed sandboxes and deletes the only local record naming
/// them, so batching the events until the loop finished meant an interrupted
/// pass reported *none* of the sandboxes it had already terminated — the one
/// class of event a billing backstop cannot lose. Each terminate can also sit
/// on the sidecar's control deadline, so `Ctrl-C` has to be able to land
/// between records rather than after the last one.
struct HostedReapStream<'a> {
    output: &'a Output,
    cancellation: &'a OperationCancellation,
    /// A stream write that failed. The reap keeps its own record of what it
    /// did; this is raised once the pass is over.
    failure: Option<RepoboxError>,
}

impl repobox_runtime_modal::HostedReapObserver for HostedReapStream<'_> {
    fn proceed(&mut self) -> bool {
        !self.cancellation.is_cancelled()
    }

    fn observed(&mut self, outcome: &repobox_runtime_modal::HostedReapOutcome) -> bool {
        let streamed = self.output.stream(
            "hosted_reaped",
            &serde_json::json!({
                "sandbox_id": outcome.sandbox_id,
                "already_gone": outcome.already_gone,
                "launch_id": outcome.launch_id,
                "record_deleted": outcome.record_deleted,
                "lock_release": outcome.lock_release,
                "unproven": outcome.unproven,
            }),
        );
        if let Err(failure) = streamed {
            self.failure = Some(failure);
            return false;
        }
        !self.cancellation.is_cancelled()
    }
}

/// `stack prune` when the Xata registry could not be resolved.
///
/// The hosted reap is machine-wide: which workspace the operator happens to be
/// standing in has nothing to do with which sandboxes this laptop is billing
/// for. Refusing the whole command because *this* manifest has no
/// `state.postgres.branch` would leave a billed sandbox with no reaper, so when
/// this machine holds hosted records the hosted half runs and the Xata half is
/// reported as `null` plus the refusal that produced it — ADR 0001 §9's
/// "unreachable backends `null` + note, never a fake zero".
///
/// A machine with no hosted records gets the original refusal, unchanged.
///
/// Each branch mirrors the key set the unified `stack prune` emits for the same
/// `--dry-run` state, with the Xata-side values `null`: a reader diffing the two
/// receipts should find the Xata half reported as unknown, not a different
/// shape. An absent key is not a `null`, so the keys stay.
/// What a hosted-only prune does when the hosted state tree could not be
/// enumerated at all — the case `HostedReapReport::planned` reports as `null`
/// rather than as an empty list.
pub(crate) enum UnenumerableTree {
    /// Report it and exit 0: `data.hosted.planned` is `null` with a note saying
    /// what could not be read, beside the Xata refusal on `xata_unavailable`.
    /// The credential gate answers this way because both halves of that receipt
    /// are honest about what they did and did not see.
    Report,
    /// Raise the Xata refusal instead. The configuration gate answers this way:
    /// a pass that inspected nothing is no substitute for the refusal it was
    /// diverted from, and an un-enumerable tree is not an empty one (#276).
    Refuse,
}

/// Everything a hosted-only prune knows about the Xata half it is standing in
/// for: the refusal that diverted it here, how that surface is named in
/// `skipped_providers`, and what to do if the hosted tree turns out not to be
/// enumerable either.
pub(crate) struct SkippedXataHalf {
    pub(crate) refusal: RepoboxError,
    pub(crate) skipped: SkippedProvider,
    pub(crate) unenumerable: UnenumerableTree,
}

pub(crate) async fn dispatch_hosted_only_prune(
    cli: &Cli,
    output: &Output,
    paths: &RepoboxPaths,
    older_than: Option<&str>,
    xata: SkippedXataHalf,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let SkippedXataHalf {
        refusal,
        skipped,
        unenumerable,
    } = xata;
    let ttl = parse_prune_ttl(older_than)?;
    let report = drive_hosted_reap(cli, output, paths, ttl, cancellation).await?;
    // The reap's own walk answers this, and it is the only walk: a preflight
    // check would have been a second enumeration, and the tree could go
    // unreadable between the two.
    if report.planned.is_none() && matches!(unenumerable, UnenumerableTree::Refuse) {
        return Err(refusal);
    }
    if cli.dry_run {
        return output.data(
            "stack prune",
            &serde_json::json!({
                "dry_run": true,
                "provider": serde_json::Value::Null,
                "targets": serde_json::Value::Null,
                "branches": serde_json::Value::Null,
                "delete_calls": serde_json::Value::Null,
                "xata_unavailable": refusal.code,
                "hosted": report,
                "providers": reachable_providers(true, false),
                "skipped_providers": vec![skipped],
            }),
        );
    }
    output.mutation(
        "stack prune",
        &serde_json::json!({
            "provider": serde_json::Value::Null,
            "deleted": serde_json::Value::Null,
            "reconciled_absent": serde_json::Value::Null,
            "targets": serde_json::Value::Null,
            "xata_unavailable": refusal.code,
            "hosted": report,
            "providers": reachable_providers(true, false),
            "skipped_providers": vec![skipped],
        }),
        "expired hosted Modal sandboxes were reaped; the Xata branch half was skipped and is reported by name",
        Some("No automatic restore is available for terminated sandboxes.".to_owned()),
        Some("Prune is irreversible; run `repobox stack up --hosted modal` to launch a new sandbox if one is still needed.".to_owned()),
    )
}

/// Run the machine-wide hosted reap, then raise the Xata refusal that follows
/// it.
///
/// A Xata *credential* that will not load is a failure, not an absent registry,
/// so it is reported as itself rather than diverted into a partial success. But
/// the reap is the backstop for a sandbox that is billing right now, and
/// refusing before it ran is exactly what the 2026-08-30 audit reproduced:
/// `stack prune --older-than 1s --dry-run` failed at `xata_api_key_missing`
/// without ever considering a hosted record, on a workspace that had no other
/// reaper. The reap's own events say what it did — they are on the stream
/// before the refusal, in JSON and human output alike — and the exit code and
/// error identity are unchanged.
pub(crate) async fn reap_hosted_before_refusal(
    cli: &Cli,
    output: &Output,
    paths: &RepoboxPaths,
    older_than: Option<&str>,
    refusal: RepoboxError,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let ttl = parse_prune_ttl(older_than)?;
    drive_hosted_reap(cli, output, paths, ttl, cancellation).await?;
    Err(refusal)
}

/// Whether this machine holds any hosted record at all.
///
/// Fail-closed: an un-enumerable state tree answers `false`, so a Xata refusal
/// is reported as itself rather than being replaced by a hosted-only prune that
/// could not have inspected anything.
pub(crate) fn machine_has_hosted_records(paths: &RepoboxPaths) -> bool {
    repobox_runtime_modal::walk_hosted_records(paths).is_some_and(|records| !records.is_empty())
}

fn parse_prune_ttl(value: Option<&str>) -> Result<chrono::Duration> {
    let value = value.ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "cli_usage_error",
            "`repobox stack prune` requires `--older-than DURATION`",
        )
        .with_suggestion("Use a whole-hour duration such as `--older-than 72h`.")
    })?;
    let hours = value
        .strip_suffix('h')
        .and_then(|hours| hours.parse::<i64>().ok())
        .filter(|hours| *hours >= 0)
        .ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "cli_usage_error",
                "`--older-than` must be a non-negative whole-hour duration such as `72h`",
            )
        })?;
    chrono::Duration::try_hours(hours).ok_or_else(|| {
        StackErrorCode::ProviderBranchListingUnavailable
            .error("the requested prune duration overflows the provider-time comparison")
    })
}

async fn inspect_remote_branches(
    dependencies: &RemoteStackDependencies<'_>,
    organization: &str,
    database: &str,
    protected_bases: &[String],
    ttl: Option<chrono::Duration>,
    cancellation: &OperationCancellation,
) -> Result<Vec<RemoteBranchRow>> {
    let listing = dependencies
        .provider
        .list_observed_branches(organization, database)
        .await
        .map_err(provider_listing_unavailable)?;
    let validated = prevalidate_observed_listing(listing, ttl)?;
    let mut rows = Vec::with_capacity(validated.len());
    for validated in validated {
        let observed = validated.observed;
        cancellation.check()?;
        let mut row = RemoteBranchRow {
            organization: organization.to_owned(),
            database: database.to_owned(),
            name: observed.branch.name.clone(),
            branch_id: observed.branch.id.clone(),
            created_at: observed.branch.created_at,
            observed_at: observed.observed_at,
            age_seconds: validated.age_seconds,
            namespace: None,
            repobox_identity_verified: false,
            reason: "not_rbx_namespace".to_owned(),
            selected: false,
        };
        if !observed.branch.name.starts_with("rbx-") {
            rows.push(row);
            continue;
        }
        if refused_base_branch(&observed.branch.name, protected_bases) {
            row.reason.clear();
            row.reason.push_str("protected_base_branch");
            rows.push(row);
            continue;
        }
        if ttl.is_some() && !validated.eligible_age {
            row.reason.clear();
            row.reason.push_str("fresh_or_equal_to_ttl");
            rows.push(row);
            continue;
        }
        match inspect_identity(
            dependencies,
            organization,
            database,
            protected_bases,
            &observed,
            cancellation,
        )
        .await
        {
            Ok(identity) => {
                row.namespace = Some(identity.namespace.clone());
                row.repobox_identity_verified = true;
                row.reason.clear();
                row.reason.push_str("verified_identity");
                row.selected = ttl.is_some();
            }
            Err(error) => {
                row.reason = format!("identity_rejected:{}", error.code);
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

async fn select_prune_candidates(
    dependencies: &RemoteStackDependencies<'_>,
    organization: &str,
    database: &str,
    protected_bases: &[String],
    ttl: chrono::Duration,
    cancellation: &OperationCancellation,
) -> Result<PruneSelection> {
    let listing = dependencies
        .provider
        .list_observed_branches(organization, database)
        .await
        .map_err(provider_listing_unavailable)?;
    let validated = prevalidate_observed_listing(listing, Some(ttl))?;
    let mut candidates = Vec::new();
    let mut rows = Vec::new();
    for validated in validated {
        let observed = validated.observed;
        cancellation.check()?;
        let mut row = RemoteBranchRow {
            organization: organization.to_owned(),
            database: database.to_owned(),
            name: observed.branch.name.clone(),
            branch_id: observed.branch.id.clone(),
            created_at: observed.branch.created_at,
            observed_at: observed.observed_at,
            age_seconds: validated.age_seconds,
            namespace: None,
            repobox_identity_verified: false,
            reason: "not_rbx_namespace".to_owned(),
            selected: false,
        };
        if !observed.branch.name.starts_with("rbx-") {
            rows.push(row);
            continue;
        }
        if refused_base_branch(&observed.branch.name, protected_bases) {
            "protected_base_branch".clone_into(&mut row.reason);
            rows.push(row);
            continue;
        }
        if !validated.eligible_age {
            "fresh_or_equal_to_ttl".clone_into(&mut row.reason);
            rows.push(row);
            continue;
        }
        let identity = match inspect_identity(
            dependencies,
            organization,
            database,
            protected_bases,
            &observed,
            cancellation,
        )
        .await
        {
            Ok(identity) => identity,
            Err(error) => {
                row.reason = format!("identity_rejected:{}", error.code);
                rows.push(row);
                continue;
            }
        };
        row.namespace = Some(identity.namespace.clone());
        row.repobox_identity_verified = true;
        "selected_verified_identity_and_age".clone_into(&mut row.reason);
        row.selected = true;
        candidates.push(PruneCandidate {
            row: row.clone(),
            observed,
        });
        rows.push(row);
    }
    Ok(PruneSelection { rows, candidates })
}

fn prevalidate_observed_listing(
    listing: repobox_core::provider::ObservedBranchListing,
    ttl: Option<chrono::Duration>,
) -> Result<Vec<ValidatedObservedBranch>> {
    if listing.branches.is_empty() {
        return Err(StackErrorCode::ProviderBranchListingUnavailable
            .error("the provider returned an empty or uncertain branch listing"));
    }
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut validated = Vec::with_capacity(listing.branches.len());
    for branch in listing.branches {
        if branch.id.is_empty()
            || branch.name.is_empty()
            || !ids.insert(branch.id.clone())
            || !names.insert(branch.name.clone())
        {
            return Err(StackErrorCode::ProviderBranchListingUnavailable
                .error("the provider returned an invalid or duplicate branch identity"));
        }
        let observed = ObservedBranch {
            branch,
            observed_at: listing.observed_at,
        };
        let (age_seconds, eligible_age) = observed_age(&observed, ttl)?;
        validated.push(ValidatedObservedBranch {
            observed,
            age_seconds,
            eligible_age,
        });
    }
    Ok(validated)
}

fn observed_age(observed: &ObservedBranch, ttl: Option<chrono::Duration>) -> Result<(i64, bool)> {
    let age = observed
        .observed_at
        .signed_duration_since(observed.branch.created_at);
    if age < chrono::Duration::zero() {
        return Err(StackErrorCode::ProviderBranchListingUnavailable
            .error("provider time precedes a branch creation timestamp"));
    }
    let seconds = age.num_seconds();
    let selected = ttl.is_some_and(|ttl| age > ttl);
    Ok((seconds, selected))
}

fn refused_base_branch(name: &str, protected_bases: &[String]) -> bool {
    ["preprod", "main", "prod"]
        .into_iter()
        .chain(protected_bases.iter().map(String::as_str))
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

fn provider_listing_unavailable(error: RepoboxError) -> RepoboxError {
    StackErrorCode::ProviderBranchListingUnavailable.error(error.message)
}

async fn inspect_identity(
    dependencies: &RemoteStackDependencies<'_>,
    organization: &str,
    database: &str,
    protected_bases: &[String],
    observed: &ObservedBranch,
    cancellation: &OperationCancellation,
) -> Result<StampIdentity> {
    let direct_url = dependencies
        .provider
        .direct_connection_url(organization, database, &observed.branch.id)
        .await?;
    let identity = dependencies
        .stamp_runner
        .inspect(dependencies.repository, &direct_url, cancellation)
        .await?;
    let expected_namespace = namespace_prefix(dependencies.project_id, &identity.environment)?;
    let expected_branch = provider_branch_name(dependencies.project_id, &identity.environment)?;
    let valid = identity.project_id == dependencies.project_id
        && identity.project_id != Uuid::nil()
        && identity.provider == "xata"
        && identity.organization == organization
        && identity.database_name == database
        && identity.branch == observed.branch.name
        && identity.branch == expected_branch
        && identity.namespace == expected_namespace
        && identity.source_branch == identity.environment
        && !refused_base_branch(&identity.branch, protected_bases)
        && !refused_base_branch(&identity.source_branch, protected_bases)
        && !identity.environment.is_empty();
    if !valid {
        return Err(RepoboxError::new(
            ErrorKind::Conflict,
            "identity_stamp_mismatch",
            "the branch identity stamp does not exactly name this Xata stack sandbox",
        )
        .with_suggestion("Do not prune the branch automatically."));
    }
    Ok(identity)
}

#[allow(clippy::too_many_arguments)]
async fn prune_candidates(
    output: &Output,
    dependencies: &RemoteStackDependencies<'_>,
    organization: &str,
    database: &str,
    protected_bases: &[String],
    ttl: chrono::Duration,
    candidates: Vec<PruneCandidate>,
    cancellation: &OperationCancellation,
) -> Result<PruneProgress> {
    if candidates.is_empty() {
        return Ok(PruneProgress::default());
    }
    let store = JobStore::new(dependencies.paths.jobs(dependencies.project_id));
    let scope = prune_scope(organization, database);
    let mut job = JobRecord::new(
        JobKind::EnvironmentPrune,
        dependencies.project_id,
        &scope,
        candidates
            .iter()
            .map(|candidate| candidate.observed.branch.id.clone()),
    );
    job.status = JobStatus::Running;
    for (step, candidate) in job.steps.iter_mut().zip(candidates) {
        step.resource = serde_json::to_value(PruneCheckpoint {
            phase: PrunePhase::Selected,
            branch_id: candidate.observed.branch.id,
            branch: candidate.observed.branch.name,
            created_at: candidate.observed.branch.created_at,
            observed_at: candidate.observed.observed_at,
            reason: candidate.row.reason,
        })
        .map_err(|error| {
            RepoboxError::new(ErrorKind::Runtime, "job_encode_failed", error.to_string())
        })?;
    }
    store.append_fsynced(&job)?;

    for step in &job.steps {
        let selected = checkpoint(step)?;
        if selected.phase == PrunePhase::Selected {
            output.stream("prune_selected", &selected)?;
        }
    }

    let result = drive_prune_job(
        output,
        dependencies,
        organization,
        database,
        protected_bases,
        ttl,
        &store,
        &mut job,
        cancellation,
    )
    .await;
    let deleted = match result {
        Ok(deleted) => deleted,
        Err(error) => {
            job.status = if error.code == "operation_interrupted" {
                JobStatus::Canceled
            } else {
                JobStatus::Failed
            };
            job.error_code = Some(error.code.clone());
            job.sequence += 1;
            job.updated_at = chrono::Utc::now();
            store.append_fsynced(&job)?;
            return Err(error);
        }
    };
    job.status = JobStatus::Succeeded;
    job.error_code = None;
    job.sequence += 1;
    job.updated_at = chrono::Utc::now();
    store.append_fsynced(&job)?;
    Ok(deleted)
}

async fn resume_prune_job(
    output: &Output,
    dependencies: &RemoteStackDependencies<'_>,
    target: &RemoteStackTarget,
    ttl: chrono::Duration,
    store: &JobStore,
    mut job: JobRecord,
    cancellation: &OperationCancellation,
) -> Result<PruneProgress> {
    job.status = JobStatus::Running;
    job.error_code = None;
    job.sequence += 1;
    job.updated_at = chrono::Utc::now();
    store.append_fsynced(&job)?;
    let result = drive_prune_job(
        output,
        dependencies,
        &target.organization,
        &target.database,
        &target.base_branches,
        ttl,
        store,
        &mut job,
        cancellation,
    )
    .await;
    let deleted = match result {
        Ok(deleted) => deleted,
        Err(error) => {
            job.status = if error.code == "operation_interrupted" {
                JobStatus::Canceled
            } else {
                JobStatus::Failed
            };
            job.error_code = Some(error.code.clone());
            job.sequence += 1;
            job.updated_at = chrono::Utc::now();
            store.append_fsynced(&job)?;
            return Err(error);
        }
    };
    job.status = JobStatus::Succeeded;
    job.error_code = None;
    job.sequence += 1;
    job.updated_at = chrono::Utc::now();
    store.append_fsynced(&job)?;
    Ok(deleted)
}

fn prune_scope(organization: &str, database: &str) -> String {
    format!("stack-prune:xata:{organization}/{database}")
}

fn resumable_prune_job(
    store: &JobStore,
    project_id: Uuid,
    scope: &str,
) -> Result<Option<JobRecord>> {
    let mut matches = Vec::new();
    for job in store.list()? {
        if job.kind != JobKind::EnvironmentPrune
            || job.project_id != project_id
            || job.environment != scope
        {
            continue;
        }
        if matches!(job.status, JobStatus::Canceled | JobStatus::Succeeded) {
            continue;
        }
        for step in &job.steps {
            checkpoint(step)?;
        }
        matches.push(job);
    }
    if matches.len() > 1 {
        return Err(StackErrorCode::ProviderBranchListingUnavailable
            .error("multiple unfinished prune jobs claim the same immutable Xata target scope"));
    }
    Ok(matches.pop())
}

fn checkpoint(step: &repobox_core::jobs::JobStep) -> Result<PruneCheckpoint> {
    serde_json::from_value(step.resource.clone()).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "job_ledger_corrupt",
            format!("invalid prune checkpoint for `{}`: {error}", step.name),
        )
    })
}

fn update_checkpoint(
    store: &JobStore,
    job: &mut JobRecord,
    index: usize,
    checkpoint: &PruneCheckpoint,
) -> Result<()> {
    let step = &mut job.steps[index];
    step.status = match checkpoint.phase {
        PrunePhase::Selected => StepStatus::Pending,
        PrunePhase::Deleting => StepStatus::Running,
        PrunePhase::Deleted => StepStatus::Succeeded,
    };
    step.attempts += u32::from(checkpoint.phase == PrunePhase::Deleting);
    step.message = Some(
        match checkpoint.phase {
            PrunePhase::Selected => "selected",
            PrunePhase::Deleting => "deleting",
            PrunePhase::Deleted => "deleted",
        }
        .to_owned(),
    );
    step.resource = serde_json::to_value(checkpoint).map_err(|error| {
        RepoboxError::new(ErrorKind::Runtime, "job_encode_failed", error.to_string())
    })?;
    job.sequence += 1;
    job.updated_at = chrono::Utc::now();
    store.append_fsynced(job)
}

#[allow(clippy::too_many_arguments)]
async fn drive_prune_job(
    output: &Output,
    dependencies: &RemoteStackDependencies<'_>,
    organization: &str,
    database: &str,
    protected_bases: &[String],
    ttl: chrono::Duration,
    store: &JobStore,
    job: &mut JobRecord,
    cancellation: &OperationCancellation,
) -> Result<PruneProgress> {
    let mut progress = PruneProgress::default();
    for index in 0..job.steps.len() {
        let mut saved = checkpoint(&job.steps[index])?;
        if saved.phase == PrunePhase::Deleted {
            continue;
        }
        if saved.phase == PrunePhase::Selected {
            cancellation.check()?;
            let current = match revalidate_prune_target(
                dependencies,
                organization,
                database,
                protected_bases,
                ttl,
                &saved,
                cancellation,
            )
            .await
            {
                Ok(current) => current,
                Err(error) if error.kind == ErrorKind::NotFound => {
                    saved.phase = PrunePhase::Deleted;
                    "reconciled_selected_exact_id_not_found".clone_into(&mut saved.reason);
                    progress.reconciled_absent += 1;
                    update_checkpoint(store, job, index, &saved)?;
                    job.steps[index].status = StepStatus::Skipped;
                    job.steps[index].message =
                        Some("selected target already absent; skipped".to_owned());
                    job.sequence += 1;
                    job.updated_at = chrono::Utc::now();
                    store.append_fsynced(job)?;
                    output.stream("prune_reconciled", &saved)?;
                    if index + 1 < job.steps.len() {
                        cancellation.check()?;
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            saved.observed_at = current.observed_at;
            saved.phase = PrunePhase::Deleting;
            "deleting_after_immediate_revalidation".clone_into(&mut saved.reason);
            update_checkpoint(store, job, index, &saved)?;
            output.stream("prune_deleting", &saved)?;
        }

        // Once `deleting` is durable, cancellation is intentionally deferred
        // until this target has a durable terminal reconciliation.
        let non_canceling = OperationCancellation::default();
        let current = match dependencies
            .provider
            .get_observed_branch(organization, database, &saved.branch_id)
            .await
        {
            Ok(current) => current,
            Err(error) if error.kind == ErrorKind::NotFound => {
                saved.phase = PrunePhase::Deleted;
                "reconciled_exact_id_not_found".clone_into(&mut saved.reason);
                progress.reconciled_absent += 1;
                update_checkpoint(store, job, index, &saved)?;
                output.stream("prune_reconciled", &saved)?;
                if index + 1 < job.steps.len() {
                    cancellation.check()?;
                }
                continue;
            }
            Err(error) => return Err(provider_listing_unavailable(error)),
        };
        revalidate_observed_target(&saved, &current, ttl)?;
        inspect_identity(
            dependencies,
            organization,
            database,
            protected_bases,
            &current,
            &non_canceling,
        )
        .await
        .map_err(|error| StackErrorCode::ProviderBranchListingUnavailable.error(error.message))?;
        let audit_event = match dependencies
            .provider
            .delete_branch_by_id(organization, database, &saved.branch_id)
            .await
        {
            Ok(()) => {
                progress.deleted += 1;
                "deleted_exact_verified_provider_id".clone_into(&mut saved.reason);
                "prune_deleted"
            }
            Err(error) if error.kind == ErrorKind::NotFound => {
                let confirmation = dependencies
                    .provider
                    .get_observed_branch(organization, database, &saved.branch_id)
                    .await;
                if !matches!(confirmation, Err(ref error) if error.kind == ErrorKind::NotFound) {
                    return Err(StackErrorCode::ProviderBranchListingUnavailable.error(
                        "delete returned not-found but exact-ID absence could not be confirmed",
                    ));
                }
                progress.reconciled_absent += 1;
                "reconciled_delete_not_found_confirmed_absent".clone_into(&mut saved.reason);
                "prune_reconciled"
            }
            Err(error) => return Err(error),
        };
        saved.phase = PrunePhase::Deleted;
        saved.observed_at = current.observed_at;
        update_checkpoint(store, job, index, &saved)?;
        output.stream(audit_event, &saved)?;
        if index + 1 < job.steps.len() {
            cancellation.check()?;
        }
    }
    Ok(progress)
}

#[allow(clippy::too_many_arguments)]
async fn revalidate_prune_target(
    dependencies: &RemoteStackDependencies<'_>,
    organization: &str,
    database: &str,
    protected_bases: &[String],
    ttl: chrono::Duration,
    saved: &PruneCheckpoint,
    cancellation: &OperationCancellation,
) -> Result<ObservedBranch> {
    let current = dependencies
        .provider
        .get_observed_branch(organization, database, &saved.branch_id)
        .await
        .map_err(|error| {
            if error.kind == ErrorKind::NotFound {
                error
            } else {
                provider_listing_unavailable(error)
            }
        })?;
    revalidate_observed_target(saved, &current, ttl)?;
    inspect_identity(
        dependencies,
        organization,
        database,
        protected_bases,
        &current,
        cancellation,
    )
    .await
    .map_err(|error| StackErrorCode::ProviderBranchListingUnavailable.error(error.message))?;
    Ok(current)
}

fn revalidate_observed_target(
    saved: &PruneCheckpoint,
    current: &ObservedBranch,
    ttl: chrono::Duration,
) -> Result<()> {
    if current.branch.id != saved.branch_id
        || current.branch.name != saved.branch
        || current.branch.created_at != saved.created_at
        || current.observed_at < saved.observed_at
    {
        return Err(StackErrorCode::ProviderBranchListingUnavailable
            .error("provider branch changed or returned non-monotonic observation during prune"));
    }
    let (_, still_old) = observed_age(current, Some(ttl))?;
    if !still_old {
        return Err(StackErrorCode::ProviderBranchListingUnavailable
            .error("provider branch no longer satisfies the strict prune age threshold"));
    }
    Ok(())
}

fn workspace_branch_request(
    context: &WorkspaceContext,
    table: &BindingTable,
    parent_id: &str,
) -> Result<Option<crate::environment::WorkspaceBranchRequest>> {
    let branched = table.bindings.iter().any(|binding| {
        binding.wire.name == "postgres"
            && table.reachability.contains("postgres")
            && binding.wire.mode == BindingMode::Branch
    });
    if !branched {
        return Ok(None);
    }
    let branch = context
        .config
        .state
        .get("postgres")
        .and_then(|state| state.branch.as_ref())
        .ok_or_else(|| {
            StackErrorCode::WorkspaceManifestInvalid
                .error("postgres branch mode requires a strict Xata descriptor")
        })?;
    branch.validate_xata()?;
    branch.validate_target(&table.environment)?;
    let canonical_name = provider_branch_name(context.config.workspace.id, &table.environment)?;
    Ok(Some(crate::environment::WorkspaceBranchRequest {
        organization: branch.organization.clone(),
        project: branch.project.clone(),
        base_branch: branch.base_branch.clone(),
        parent_id: parent_id.to_owned(),
        canonical_name,
        region: branch.region.clone(),
        instance_type: branch.instance_type.clone(),
        postgres_version: branch.postgres_version.clone(),
        replicas: u8::try_from(branch.replicas).map_err(|_| {
            StackErrorCode::WorkspaceManifestInvalid.error("Xata replicas exceed 255")
        })?,
        runtime_role: branch.runtime_role.clone(),
    }))
}

async fn workspace_branch_handoff(
    context: &WorkspaceContext,
    table: &BindingTable,
    dependencies: &WorkspaceBranchDependencies<'_>,
    runtime_role_password: &str,
    cancellation: &OperationCancellation,
) -> Result<(crate::environment::WorkspaceBranchRequest, url::Url)> {
    let request =
        workspace_branch_request(context, table, &dependencies.parent_id)?.ok_or_else(|| {
            StackErrorCode::WorkspaceManifestInvalid
                .error("workspace branch dependencies were supplied for a non-branch stack")
        })?;
    let journal = context
        .paths
        .workspace_state(context.config.workspace.id, &table.environment)
        .join("stack")
        .join("branch-lifecycle.json");
    let runtime = crate::environment::EnvironmentManager::workspace_branch_handoff(
        dependencies.provider,
        dependencies.stamp_runner,
        &context.workspace_root,
        context.config.workspace.id,
        &table.environment,
        journal,
        &request,
        runtime_role_password,
        cancellation,
    )
    .await?;
    Ok((request, runtime))
}

fn workspace_branch_runtime_role_password(
    context: &WorkspaceContext,
    table: &BindingTable,
    tooling_bundle: &BTreeMap<String, String>,
    cached_master_key: Option<&str>,
) -> Result<String> {
    let master_key = tooling_bundle
        .get(WORKSPACE_MASTER_KEY)
        .filter(|value| !value.is_empty())
        .map(String::as_str)
        .or(cached_master_key)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "workspace_master_key_missing",
                "REPOBOX_WORKSPACE_MASTER_KEY is absent from preprod:/repobox and the local cache",
            )
            .with_suggestion(
                "Run `infisical run --env=preprod --path=/repobox -- repobox stack up --no-input` so the machine identity can supply the workspace master key.",
            )
        })?;
    Ok(derive_stable_secret(
        master_key.as_bytes(),
        context.config.workspace.id,
        &table.environment,
        "XATA_PEPPER_APP_PASSWORD",
    ))
}

fn apply_workspace_branch_url(
    manifest: &WorkspaceConfig,
    variables: &mut BTreeMap<String, String>,
    url: &url::Url,
) {
    if let Some(postgres) = manifest.state.get("postgres") {
        for name in postgres.env.keys() {
            variables.insert(name.clone(), url.as_str().to_owned());
        }
    }
}

/// Plan `stack up --dry-run` against an already-loaded workspace.
///
/// Used by `repobox init --workspace` to return one planner result without
/// looping. Init plans against empty flag/env selections so leftover
/// `REPOBOX_LOCAL`/`REPOBOX_BRANCH`/`REPOBOX_IMAGE` cannot fail a skeleton
/// that has no bindings. The live `stack up --dry-run` path stays the source
/// of truth for flag handling, streaming, and confirmation.
pub(crate) async fn plan_stack_up(
    context: &WorkspaceContext,
    repository: &Path,
) -> Result<StackPlan> {
    let args = StackUpArgs {
        environment: EnvironmentSelector::default(),
        local: Vec::new(),
        shared: Vec::new(),
        branch: Vec::new(),
        runtime: None,
        hosted: Vec::new(),
        off: Vec::new(),
        image: Vec::new(),
        write: false,
        detach: false,
        no_tui: false,
        frontend_root: None,
        harness_root: None,
        data: None,
        scenario: None,
        public: false,
        no_desktop: false,
        snapshot: None,
        share: None,
    };
    validate_explicit_mode_flags(&context.config, &args)?;
    let environment = selected_environment(repository, None, true).await?;
    let mut table = resolve_modes(
        &context.config,
        &environment,
        &ModeSelections::default(),
        false,
    )?;
    validate_write_escalation_mode(&table, false)?;
    let (attachments, generated_config) = prepare_stack_attachments(context, &table, true)?;
    pin_image_bindings(&context.config, &mut table)?;
    enforce_pinned_image_build_args(&context.config, &table, None, None)?;
    Ok(stack_plan(
        context,
        &table,
        "up",
        planned_stack_environment(&context.config, &table, &attachments, false)?,
        generated_config.as_ref(),
    ))
}

/// Dispatch a `repobox stack` subcommand.
pub async fn dispatch(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: StackCommand,
    cancellation: &OperationCancellation,
) -> Result<()> {
    Box::pin(dispatch_with_workspace_branch(
        cli,
        output,
        repository,
        command,
        cancellation,
        None,
    ))
    .await
}

pub(crate) async fn dispatch_with_workspace_branch(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: StackCommand,
    cancellation: &OperationCancellation,
    workspace_branch: Option<WorkspaceBranchDependencies<'_>>,
) -> Result<()> {
    let context = WorkspaceContext::load(repository)?;
    match command {
        StackCommand::Up(args) => {
            let mut args = args;
            let hosted_runtime = take_hosted_runtime(&context.config, &mut args, output)?;
            // Both refusals are parse-time, so `--dry-run` never previews a
            // launch these would have stopped: a flag the selected runtime
            // cannot honour, and a root that is not a worktree on this host.
            refuse_daytona_only_flags(hosted_runtime.unwrap_or(RuntimeSelector::Local), &args)?;
            refuse_unusable_scenario(&args)?;
            hosted_roots(&context, Some(&args)).validate()?;
            validate_explicit_mode_flags(&context.config, &args)?;
            // Before the environment is resolved, and so before `--dry-run`
            // returns its plan or either launch path spends anything: a plan
            // that previews a launch which cannot succeed is worse than no
            // plan (platform#262).
            refuse_missing_workspace_members(&context)?;
            let environment = selected_environment(
                repository,
                args.environment.environment.as_deref(),
                cli.dry_run,
            )
            .await?;
            let flags = explicit_mode_selections(&args)?;
            let environment_selections = environment_mode_selections_from_os()?;
            let mut table = resolve_modes_with_hosted_runtime(
                &context.config,
                &environment,
                &ModeSelections {
                    flags,
                    env: environment_selections,
                },
                cli.yes,
                hosted_runtime,
            )?;
            if hosted_runtime == Some(RuntimeSelector::Modal) {
                refuse_hosted_branch_postgres(&table)?;
            }
            validate_write_escalation_mode(&table, args.write)?;
            require_write_escalation_approval(cli, args.write)?;
            let (attachments, generated_config) =
                prepare_stack_attachments(&context, &table, true)?;
            pin_image_bindings(&context.config, &mut table)?;
            enforce_pinned_image_build_args(&context.config, &table, None, None)?;

            if cli.dry_run {
                let mut plan = stack_plan(
                    &context,
                    &table,
                    "up",
                    planned_stack_environment(&context.config, &table, &attachments, args.write)?,
                    generated_config.as_ref(),
                );
                // The preview is the only place a caller can read the hosted
                // supervisor's boot-fatal compositions *before* a billed
                // sandbox exists — and `repobox stack up --hosted modal
                // --dry-run --json` is the documented way to look. Carrying
                // the same warnings the launch carries is the whole point.
                let hosted_contract = (hosted_runtime == Some(RuntimeSelector::Modal))
                    .then(|| hosted_supervisor_contract(&table));
                let seed_role = seed_role_for_checkout(&context.workspace_root);
                if let Some(contract) = &hosted_contract {
                    plan.warnings
                        .extend(hosted_supervisor_warnings(contract, seed_role));
                }
                output.stream("plan", &plan)?;
                if let Some(contract) = &hosted_contract {
                    let control_names = SUPERVISOR_CONTROL_NAMES
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect::<Vec<_>>();
                    output.stream(
                        "hosted_supervisor_contract",
                        &hosted_supervisor_contract_event(
                            contract,
                            seed_role,
                            &control_names,
                            false,
                        ),
                    )?;
                }
                output.stream(
                    "runtime_groups",
                    &serde_json::json!({
                        "schema_version": 1,
                        "instances": runtime_group_descriptors(&context, &table)?,
                    }),
                )?;
                output.stream("secret_sources", &planned_secret_sources(&context.config))?;
                return output.stream_mutation(
                    &plan,
                    Some("repobox stack down".to_owned()),
                    Some("stop the planned stack processes".to_owned()),
                );
            }
            // Launch-time mutual exclusion. One workspace environment must
            // never be able to *create* a second stack on the other side: the
            // two do not see each other, and the loser keeps running (and, for
            // a sandbox, keeps billing) behind whichever one the read surfaces
            // happen to report. Enforced on the create path only — `--dry-run`
            // creates nothing, and previewing the plan you would get after a
            // teardown is legitimate.
            if let Some(hosted) = hosted_runtime {
                refuse_launch_over_live_local_stack(&context, &table.environment, hosted).await?;
                refuse_launch_over_hosted_sandbox(&context, &table.environment, Some(hosted))?;
                // `args.detach` is deliberately not forwarded: the sandbox is
                // already detached, and the readiness gate runs either way.
                //
                // Dispatched on the selector rather than through the runtime
                // trait: launch is the one verb that trait deliberately does
                // not carry, because Modal bakes a checkout into an image
                // where Daytona creates once and resumes.
                let roots = hosted_roots(&context, Some(&args));
                return match hosted {
                    RuntimeSelector::Daytona => {
                        let options = DaytonaLaunchOptions::from_args(roots, &args);
                        launch_hosted_daytona(output, &context, &table, &options, cancellation)
                            .await
                    }
                    _ => {
                        launch_hosted_modal_stub(output, &context, &table, &roots, cancellation)
                            .await
                    }
                };
            }
            refuse_launch_over_hosted_sandbox(&context, &table.environment, None)?;
            let state_path = stack_state_path(&context, &table.environment);
            ensure_process_lifecycle_supported()?;
            let _launch_reservation = StackLaunchReservation::acquire(&state_path)?;
            let mut state_reservation = StackStateReservation::acquire(&state_path)?;
            ensure_stack_state_absent(&state_path).await?;
            let (
                base_bundle,
                backend_provenance,
                mut tooling_bundle,
                app_role_bundle,
                divergent_bundle,
            ) = materialize_stack_bundles(&context.config, args.write, cancellation).await?;
            let cached_master =
                cached_workspace_master_key(&context, &tooling_bundle, cli.no_input)?;
            let workspace_branch_password = if workspace_branch_request(
                &context,
                &table,
                workspace_branch
                    .as_ref()
                    .map_or("", |deps| deps.parent_id.as_str()),
            )?
            .is_some()
            {
                let password = workspace_branch_runtime_role_password(
                    &context,
                    &table,
                    &tooling_bundle,
                    cached_master.as_deref(),
                )?;
                let dependencies = workspace_branch.as_ref().ok_or_else(|| {
                    StackErrorCode::WorkspaceBranchConfirmationRequired
                        .error("workspace branch execution requires an approved provider boundary")
                })?;
                let (_, runtime) = workspace_branch_handoff(
                    &context,
                    &table,
                    dependencies,
                    &password,
                    cancellation,
                )
                .await?;
                tooling_bundle.insert(
                    WORKSPACE_BRANCH_DATABASE_URL.to_owned(),
                    runtime.as_str().to_owned(),
                );
                Some(password)
            } else {
                None
            };
            let environment = resolve_stack_environment(
                &context.config,
                &table,
                &attachments,
                BaseBundleRef::with_sources(&base_bundle, &backend_provenance, &divergent_bundle),
                &tooling_bundle,
                app_role_bundle.as_ref(),
                cached_master.as_deref(),
            )?;
            cache_provisioned_workspace_master_key(&context, &tooling_bundle)?;
            let (attachments, generated_config) =
                prepare_stack_attachments(&context, &table, false)?;
            let plan = stack_plan(
                &context,
                &table,
                "up",
                resolved_environment_assignments(
                    &context.config,
                    &attachments,
                    &environment,
                    args.write,
                ),
                generated_config.as_ref(),
            );
            output.stream("plan", &plan)?;
            enforce_pinned_image_build_args(
                &context.config,
                &table,
                Some(&environment.variables),
                cached_master.as_deref(),
            )?;

            let recipes = local_exec_recipes(&context, &table)?;
            let recorded_at_unix_ms = unix_time_ms()?;
            let launches = recipes
                .into_iter()
                .map(|(binding, working_directory, argv)| {
                    let token = Uuid::new_v4().to_string();
                    (binding, working_directory, argv, token)
                })
                .collect::<Vec<_>>();
            let expected_processes = launches.len();
            let invocation_id = Uuid::new_v4().to_string();
            let compose_runtime =
                prepare_compose_supervisor(&context, &table, &environment, &invocation_id).await?;
            let persisted_runtimes = compose_runtime
                .as_ref()
                .map(|(_, runtime)| vec![runtime.clone()])
                .unwrap_or_default();
            let pending_state = PersistedStackState {
                state_version: STACK_STATE_VERSION,
                invocation_id,
                launch_complete: false,
                status: sanitize_status(stack_status_from_table(&table, &BTreeMap::new())),
                processes: launches
                    .iter()
                    .map(|(binding, _, _, token)| PersistedProcessState {
                        binding: binding.clone(),
                        launch_token_sha256: launch_token_digest(token),
                        phase: PersistedProcessPhase::Pending,
                        supervisor_pid: None,
                        process_group_id: None,
                        supervisor_start_identity: None,
                        workload_pid: None,
                        workload_start_identity: None,
                        started_at_unix_ms: None,
                        native_control: None,
                    })
                    .collect(),
                runtimes: persisted_runtimes,
                recorded_at_unix_ms,
            };
            let invocation_identity = pending_state.invocation_identity();
            if let Some((supervisor, _)) = &compose_runtime {
                let start = persist_stack_state_before_runtime_start(
                    &state_path,
                    &pending_state,
                    &|stage| {
                        if stage == "pre_start_inspection" {
                            crash_stack_coordinator_at("pending_journal");
                        }
                    },
                    // P3-4A inspects again inside managed Compose start. This
                    // future is the post-fsync, pre-Docker seam the tests hook.
                    async { Ok::<(), RepoboxError>(()) },
                    supervisor.start_all(true, cancellation),
                )
                .await?;
                if let Err(failure) = start {
                    persist_runtime_cleanup_attempt_locked(
                        &state_path,
                        &invocation_identity,
                        &failure.rollback,
                    )?;
                    return Err(failure.error);
                }
                // Compose has confirmed the containers are up; this confirms they
                // answer. A code binding launched between the two fails at startup
                // for a reason that has nothing to do with its own code.
                if let Err(error) = await_local_state_readiness(&table, cancellation).await {
                    let rollback = supervisor.cleanup_all_detailed(cancellation).await;
                    persist_runtime_cleanup_attempt_locked(
                        &state_path,
                        &invocation_identity,
                        &rollback,
                    )?;
                    // A rollback that left containers behind is what the next
                    // `stack up` refuses on, so it must not be hidden by the
                    // readiness failure that caused it.
                    return Err(rollback.surfaced_error(error));
                }
            } else {
                write_stack_state(&state_path, &pending_state)?;
                crash_stack_coordinator_at("pending_journal");
            }
            state_reservation.release();
            let mut processes = tokio::task::JoinSet::new();
            let mut spawned_receivers = Vec::new();
            let output_lock = std::sync::Arc::new(std::sync::Mutex::new(()));
            let mut launch_runtime_urls = Vec::with_capacity(launches.len());
            for _ in &launches {
                let runtime = if let Some(dependencies) = workspace_branch.as_ref()
                    && workspace_branch_request(&context, &table, &dependencies.parent_id)?
                        .is_some()
                {
                    let password = workspace_branch_password.as_deref().ok_or_else(|| {
                        StackErrorCode::WorkspaceBranchIdentityUnverified
                            .error("workspace runtime-role password was unavailable")
                    })?;
                    Some(
                        workspace_branch_handoff(
                            &context,
                            &table,
                            dependencies,
                            password,
                            cancellation,
                        )
                        .await?
                        .1,
                    )
                } else {
                    None
                };
                launch_runtime_urls.push(runtime);
            }
            for ((binding, working_directory, argv, launch_token), runtime) in
                launches.into_iter().zip(launch_runtime_urls)
            {
                let recorded_binding = binding.clone();
                let process_output = output.clone();
                let launch_member = table
                    .bindings
                    .iter()
                    .find(|candidate| candidate.wire.name == binding)
                    .and_then(|candidate| candidate.wire.member.as_deref());
                let mut variables = environment_for_member(&environment, launch_member);
                let mut redactor = environment.redactor.clone();
                if let Some(runtime) = runtime {
                    apply_workspace_branch_url(&context.config, &mut variables, &runtime);
                    redactor.add(runtime.as_str());
                }
                let process_cancellation = cancellation.clone();
                let process_output_lock = output_lock.clone();
                let detach = args.detach;
                let (spawned_sender, spawned_receiver) = tokio::sync::oneshot::channel();
                spawned_receivers.push((recorded_binding.clone(), spawned_receiver));
                let supervisor_state_path = state_path.clone();
                processes.spawn(async move {
                    {
                        let _guard = process_output_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        process_output
                            .stream("process_started", &serde_json::json!({"binding": binding}))?;
                    }
                    let result = crate::app::run_stack_process(
                        &process_output,
                        &working_directory,
                        &argv,
                        &variables,
                        redactor,
                        &process_cancellation,
                        crate::app::StackProcessOptions {
                            inherit_stdin: false,
                            output_lock: process_output_lock.clone(),
                            detach,
                            spawned: Some(spawned_sender),
                            supervisor: Some(crate::app::StackSupervisorLaunch {
                                state_path: supervisor_state_path,
                                binding: recorded_binding,
                                launch_token,
                            }),
                            report_completed_exit: false,
                        },
                    )
                    .await;
                    if result.is_ok() && !detach {
                        let _guard = process_output_lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        process_output
                            .stream("process_stopped", &serde_json::json!({"binding": binding}))?;
                    }
                    result
                });
            }
            let mut spawn_error = None;
            let mut launch_authorizations = Vec::new();
            for (binding, receiver) in spawned_receivers {
                let Ok(spawned) = receiver.await else {
                    spawn_error.get_or_insert_with(|| {
                        RepoboxError::new(
                            ErrorKind::Runtime,
                            "native_runtime_failed",
                            format!(
                                "stack process `{binding}` exited before identity was recorded"
                            ),
                        )
                        .with_suggestion(
                            "Inspect the binding's exec recipe, then retry `repobox stack up`.",
                        )
                    });
                    continue;
                };
                let Some(authorization) = spawned.authorization else {
                    spawn_error.get_or_insert_with(|| {
                        invalid_stack_state(format!(
                            "stack supervisor `{binding}` did not provide a launch gate"
                        ))
                    });
                    continue;
                };
                launch_authorizations.push((binding, authorization));
            }
            if let Some(error) = spawn_error {
                let cleanup = cleanup_failed_stack_launch(
                    &state_path,
                    &invocation_identity,
                    compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                    cancellation,
                )
                .await;
                cancellation.cancel();
                while processes.join_next().await.is_some() {}
                cleanup?;
                return Err(error);
            }
            let registration_deadline = tokio::time::Instant::now() + STACK_LOCK_TIMEOUT;
            let state = loop {
                let registered = with_stack_lock(&state_path, || {
                    let mut state = read_stack_state(&state_path)?;
                    if state.processes.len() == expected_processes
                        && state.processes.iter().all(|process| {
                            process.phase == PersistedProcessPhase::SupervisorRegistered
                        })
                    {
                        state.launch_complete = true;
                        write_stack_state(&state_path, &state)?;
                        crash_stack_coordinator_at("launch_complete_before_gate");
                        Ok(Some(state))
                    } else {
                        Ok(None)
                    }
                })?;
                if let Some(state) = registered {
                    break state;
                }
                if tokio::time::Instant::now() >= registration_deadline {
                    spawn_error = Some(invalid_stack_state(
                        "timed out waiting for supervisor registration",
                    ));
                    break with_stack_lock(&state_path, || read_stack_state(&state_path))?;
                }
                tokio::time::sleep(STACK_LOCK_BACKOFF).await;
            };
            if let Some(error) = spawn_error {
                let cleanup = cleanup_failed_stack_launch(
                    &state_path,
                    &invocation_identity,
                    compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                    cancellation,
                )
                .await;
                cancellation.cancel();
                while processes.join_next().await.is_some() {}
                cleanup?;
                return Err(error);
            }
            for (binding, authorization) in launch_authorizations {
                if authorization.send(()).is_err() {
                    spawn_error.get_or_insert_with(|| {
                        invalid_stack_state(format!(
                            "stack supervisor `{binding}` exited before gate release"
                        ))
                    });
                }
            }
            if let Some(error) = spawn_error {
                let cleanup = cleanup_failed_stack_launch(
                    &state_path,
                    &invocation_identity,
                    compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                    cancellation,
                )
                .await;
                cancellation.cancel();
                while processes.join_next().await.is_some() {}
                cleanup?;
                return Err(error);
            }
            let workload_deadline = tokio::time::Instant::now() + STACK_LOCK_TIMEOUT;
            loop {
                let running = with_stack_lock(&state_path, || {
                    let state = read_stack_state(&state_path)?;
                    Ok(state.processes.len() == expected_processes
                        && state
                            .processes
                            .iter()
                            .all(|process| process.phase == PersistedProcessPhase::Running))
                })?;
                if running {
                    break;
                }
                if tokio::time::Instant::now() >= workload_deadline {
                    let error = invalid_stack_state(
                        "timed out waiting for supervised workloads to become durable",
                    );
                    let cleanup = cleanup_failed_stack_launch(
                        &state_path,
                        &invocation_identity,
                        compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                        cancellation,
                    )
                    .await;
                    cancellation.cancel();
                    while processes.join_next().await.is_some() {}
                    cleanup?;
                    return Err(error);
                }
                tokio::time::sleep(STACK_LOCK_BACKOFF).await;
            }
            let _ = state;
            // Built before it is started, so every later failure — including a
            // partial `compose up` — unwinds through the same path that stops
            // the image container before the state recording it is removed.
            let image_runtime = match image_binding_runtime(&context, &table, &environment) {
                Ok(runtime) => runtime,
                Err(error) => {
                    let cleanup = cleanup_failed_stack_launch(
                        &state_path,
                        &invocation_identity,
                        compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                        cancellation,
                    )
                    .await;
                    cancellation.cancel();
                    while processes.join_next().await.is_some() {}
                    cleanup?;
                    return Err(error);
                }
            };
            if let Some(runtime) = image_runtime.as_ref()
                && let Err(error) = runtime.start_quiet(&environment.variables).await
            {
                let (stopped, cleanup) = unwind_started_image_launch(
                    &state_path,
                    &invocation_identity,
                    image_runtime.as_ref(),
                    compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                    cancellation,
                )
                .await;
                cancellation.cancel();
                while processes.join_next().await.is_some() {}
                cleanup?;
                stopped?;
                return Err(error);
            }
            while let Some(result) = processes.join_next().await {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let (stopped, cleanup) = unwind_started_image_launch(
                            &state_path,
                            &invocation_identity,
                            image_runtime.as_ref(),
                            compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                            cancellation,
                        )
                        .await;
                        cancellation.cancel();
                        while processes.join_next().await.is_some() {}
                        cleanup?;
                        stopped?;
                        return Err(error);
                    }
                    Err(error) => {
                        let (stopped, cleanup) = unwind_started_image_launch(
                            &state_path,
                            &invocation_identity,
                            image_runtime.as_ref(),
                            compose_runtime.as_ref().map(|(supervisor, _)| supervisor),
                            cancellation,
                        )
                        .await;
                        cancellation.cancel();
                        while processes.join_next().await.is_some() {}
                        cleanup?;
                        stopped?;
                        return Err(RepoboxError::new(
                            ErrorKind::Runtime,
                            "native_runtime_failed",
                            format!("stack process task failed: {error}"),
                        ));
                    }
                }
            }
            if !args.detach {
                // Reverse start order: the image runtime came up after the
                // Compose group, so it is stopped before that group's cleanup.
                stop_started_image_runtime(image_runtime.as_ref()).await?;
                if let Some((supervisor, _)) = &compose_runtime {
                    cleanup_runtime_supervisor_and_persist(
                        &state_path,
                        &invocation_identity,
                        supervisor,
                        cancellation,
                    )
                    .await?;
                }
                with_stack_lock(&state_path, || {
                    remove_stack_state_if_invocation_matches(&state_path, &invocation_identity)
                        .map(|_| ())
                })?;
            }
            output.stream_mutation(
                &plan,
                Some("repobox stack down".to_owned()),
                Some("stop the stack processes".to_owned()),
            )
        }
        StackCommand::Exec(args) => {
            if args.command.is_empty() {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "cli_usage_error",
                    "`repobox stack exec` requires a command after `--`",
                )
                .with_suggestion("Run `repobox stack exec -- COMMAND [ARGS...]`."));
            }
            let environment = selected_environment(
                repository,
                args.environment.environment.as_deref(),
                cli.dry_run,
            )
            .await?;
            // The audit's finding was `stack exec` silently running on the
            // *host* against this workspace's shared preprod environment while
            // the stack the agent addressed lived in a sandbox. Wave 1 refused
            // that; this runs it where the caller meant. Only a record that
            // proves a sandbox routes here — a stranded reservation falls
            // through to the local path exactly as it did before.
            if let Some(record) = hosted_record_for(&context, &environment)? {
                return hosted_stack_exec(
                    output,
                    &context,
                    &environment,
                    &record,
                    &args.command,
                    cli.dry_run,
                    cancellation,
                )
                .await;
            }
            let table = resolve_modes(
                &context.config,
                &environment,
                &ModeSelections {
                    flags: BTreeMap::new(),
                    env: environment_mode_selections_from_os()?,
                },
                cli.yes,
            )?;
            reject_shared_migration(&table, &args.command)?;
            let (attachments, generated_config) =
                prepare_stack_attachments(&context, &table, true)?;
            if cli.dry_run {
                let plan = stack_plan(
                    &context,
                    &table,
                    "exec",
                    planned_stack_environment(&context.config, &table, &attachments, false)?,
                    generated_config.as_ref(),
                );
                output.stream("plan", &plan)?;
                output.stream("secret_sources", &planned_secret_sources(&context.config))?;
                return output.stream_mutation(
                    &plan,
                    Some("repobox stack down".to_owned()),
                    Some("stop any processes started for this stack".to_owned()),
                );
            }
            // `stack exec` runs one command that belongs to no member, so it
            // takes the shared bundle as-is: divergent names stay on the
            // backend copy.
            let (base_bundle, backend_provenance, mut tooling_bundle, _, divergent_bundle) =
                materialize_stack_bundles(&context.config, false, cancellation).await?;
            let cached_master =
                cached_workspace_master_key(&context, &tooling_bundle, cli.no_input)?;
            let workspace_branch_password = if workspace_branch_request(
                &context,
                &table,
                workspace_branch
                    .as_ref()
                    .map_or("", |deps| deps.parent_id.as_str()),
            )?
            .is_some()
            {
                let password = workspace_branch_runtime_role_password(
                    &context,
                    &table,
                    &tooling_bundle,
                    cached_master.as_deref(),
                )?;
                let dependencies = workspace_branch.as_ref().ok_or_else(|| {
                    StackErrorCode::WorkspaceBranchConfirmationRequired
                        .error("workspace branch execution requires an approved provider boundary")
                })?;
                let (_, runtime) = workspace_branch_handoff(
                    &context,
                    &table,
                    dependencies,
                    &password,
                    cancellation,
                )
                .await?;
                tooling_bundle.insert(
                    WORKSPACE_BRANCH_DATABASE_URL.to_owned(),
                    runtime.as_str().to_owned(),
                );
                Some(password)
            } else {
                None
            };
            let environment = resolve_stack_environment(
                &context.config,
                &table,
                &attachments,
                BaseBundleRef::with_sources(&base_bundle, &backend_provenance, &divergent_bundle),
                &tooling_bundle,
                None,
                cached_master.as_deref(),
            )?;
            cache_provisioned_workspace_master_key(&context, &tooling_bundle)?;
            let (attachments, generated_config) =
                prepare_stack_attachments(&context, &table, false)?;
            let plan = stack_plan(
                &context,
                &table,
                "exec",
                resolved_environment_assignments(
                    &context.config,
                    &attachments,
                    &environment,
                    false,
                ),
                generated_config.as_ref(),
            );
            output.stream("plan", &plan)?;
            let mut variables = environment.variables;
            let mut redactor = environment.redactor;
            if let Some(dependencies) = workspace_branch.as_ref()
                && workspace_branch_request(&context, &table, &dependencies.parent_id)?.is_some()
            {
                let password = workspace_branch_password.as_deref().ok_or_else(|| {
                    StackErrorCode::WorkspaceBranchIdentityUnverified
                        .error("workspace runtime-role password was unavailable")
                })?;
                let (_, runtime) = workspace_branch_handoff(
                    &context,
                    &table,
                    dependencies,
                    password,
                    cancellation,
                )
                .await?;
                apply_workspace_branch_url(&context.config, &mut variables, &runtime);
                redactor.add(runtime.as_str());
            }
            let child_exit = crate::app::run_stack_exec_process(
                output,
                repository,
                &args.command,
                &variables,
                redactor,
                cancellation,
                crate::app::StackProcessOptions {
                    inherit_stdin: !cli.no_input,
                    output_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
                    detach: false,
                    spawned: None,
                    supervisor: None,
                    report_completed_exit: true,
                },
            )
            .await?;
            // A result event means a completed child carrying exit_code.
            // Interrupts must keep operation_interrupted with no result.
            let Some(exit_code) = child_exit else {
                return Err(repobox_process::operation_interrupted()
                    .with_suggestion("Re-run `repobox stack exec`."));
            };
            let mut resource = serde_json::to_value(&plan).map_err(|error| {
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "output_encode_failed",
                    error.to_string(),
                )
            })?;
            resource["exit_code"] = serde_json::json!(exit_code);
            output.stream_mutation(
                &resource,
                Some("repobox stack down".to_owned()),
                Some("stop any processes started for this stack".to_owned()),
            )?;
            if exit_code != 0 {
                std::process::exit(i32::from(exit_code));
            }
            Ok(())
        }
        StackCommand::Down(args) => {
            let environment =
                selected_environment(repository, args.environment.environment.as_deref(), false)
                    .await?;
            // `stack down` is the other half of the orphan sweep: a launch
            // killed by a `SIGKILL` leaves its plaintext bundle behind, and
            // tearing the stack down is exactly when an operator expects the
            // machine to be left clean. It reaps by launch-id ownership, so
            // tearing one checkout down cannot strand another checkout's
            // in-flight launch. Best effort, and never fatal.
            sweep_orphaned_hosted_secret_files(&context.paths);
            // A checkout lock with no record is the stranded state a failed
            // create used to leave behind; `down` must be able to clear it even
            // though `has_records()` is false (ADR 0001 §8). The lock is
            // checkout-scoped while records are environment-scoped, so only a
            // lock this environment owns counts: a `down` on some other
            // environment must not free a live launch's checkout (ADR 0001:413).
            // A lock whose owner cannot be read counts as present so `--force`
            // can reach it; the release itself still refuses without `--force`.
            // Records are read across every provider and the lock through the
            // provider-free path both halves now share, so neither question is
            // answered by one runtime on behalf of all of them.
            let hosted_present = !hosted_records_for(&context, &environment)?.is_empty()
                || HostedCheckoutLock::is_held_by(
                    &context.paths,
                    &context.workspace_root,
                    &environment,
                )
                || HostedCheckoutLock::owner_unknown(&context.paths, &context.workspace_root);
            if hosted_present {
                terminate_hosted_modal_stub(
                    cli,
                    output,
                    &context,
                    &environment,
                    args.force,
                    args.delete,
                )
                .await?;
            }
            let state_path = stack_state_path(&context, &environment);
            let state = match with_stack_lock(&state_path, || read_stack_state(&state_path)) {
                Ok(state) => state,
                Err(error)
                    if hosted_present && error.code == StackErrorCode::StackNotRunning.code() =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let invocation_identity = state.invocation_identity();
            let registered = registered_process_state(state.clone());
            for process in &registered.processes {
                verify_persisted_process_owner(process)?;
                if process.native_control.is_some() {
                    let _ = native_journal_view(&state_path, &process.binding)?;
                }
            }
            if !cli.dry_run {
                for process in registered.processes.iter().rev() {
                    if process.native_control.is_some() {
                        crate::app::native_control_request(
                            &state_path,
                            &process.binding,
                            repobox_process::NativeControlRequest::Down,
                        )
                        .await?;
                    }
                }
                if let Some(supervisor) = persisted_compose_supervisor(&context, &state)? {
                    cleanup_runtime_supervisor_and_persist(
                        &state_path,
                        &invocation_identity,
                        &supervisor,
                        cancellation,
                    )
                    .await?;
                }
                if !registered.processes.is_empty() {
                    stop_persisted_processes(&state_path, &registered).await?;
                }
                stop_image_bindings_from_status(&context, &state.status).await?;
                with_stack_lock(&state_path, || {
                    let current = read_stack_state(&state_path)?;
                    if current.invocation_identity() != invocation_identity {
                        return Ok(());
                    }
                    if current
                        .runtimes
                        .iter()
                        .all(|runtime| runtime.cleanup_complete)
                    {
                        remove_stack_state_if_invocation_matches(&state_path, &invocation_identity)
                            .map(|_| ())
                    } else {
                        Ok(())
                    }
                })?;
            }
            output.mutation(
                "stack down",
                &serde_json::json!({
                    "workspace": state.status.workspace,
                    "environment": state.status.environment,
                    "stopped": !cli.dry_run,
                }),
                if cli.dry_run {
                    "stack shutdown validated; no processes were signalled"
                } else {
                    "stack processes stopped"
                },
                Some(format!(
                    "repobox stack up --environment {environment} --detach --yes"
                )),
                Some("restart the stopped stack processes".to_owned()),
            )
        }
        StackCommand::Status(args) => {
            let environment =
                selected_environment(repository, args.environment.as_deref(), false).await?;
            if let Some(record) = hosted_record_for(&context, &environment)? {
                // Launches are now mutually exclusive, but a state from before
                // that landed — or one built by hand — can still hold both. Say
                // so instead of silently reporting the hosted side and leaving
                // a live local stack unmentioned.
                let local_also_live = local_stack_is_also_live(&context, &environment).await?;
                return hosted_stack_status(
                    output,
                    &context,
                    &environment,
                    &record,
                    local_also_live,
                )
                .await;
            }
            let state_path = stack_state_path(&context, &environment);
            let state = with_stack_lock(&state_path, || read_stack_state(&state_path))?;
            let mut status = status_with_liveness(state.clone())?;
            let mut native_instances = Vec::new();
            for process in state
                .processes
                .iter()
                .filter(|process| process.native_control.is_some())
            {
                // A supervisor that is conclusively gone cannot authenticate
                // an endpoint request. Preserve the existing read-only status
                // behavior and report the liveness observation assembled
                // above; identity mismatches still proceed to the strict
                // endpoint verifier and fail closed.
                if let Some(supervisor_pid) = process.supervisor_pid
                    && observed_process_start_identity(supervisor_pid)?.is_none()
                {
                    continue;
                }
                let response = crate::app::native_control_request(
                    &state_path,
                    &process.binding,
                    repobox_process::NativeControlRequest::Status,
                )
                .await?;
                if let repobox_process::NativeControlResponse::Status { phase, pid, .. } = response
                    && let Some(row) = status
                        .bindings
                        .iter_mut()
                        .find(|row| row.binding.name == process.binding)
                {
                    row.pid = pid;
                    row.health_state = if phase == "running" {
                        BindingHealth::Healthy
                    } else {
                        BindingHealth::Unhealthy
                    };
                    row.detail = (phase != "running")
                        .then(|| format!("Native workload is in terminal phase `{phase}`"));
                    native_instances.push(serde_json::json!({
                        "name": process.binding,
                        "member": row.binding.member,
                        "driver": "native",
                        "services": [{
                            "name": process.binding,
                            "state": phase,
                            "health": null,
                            "instance": process.binding,
                        }],
                    }));
                }
            }
            let mut instances = Vec::new();
            if let Some(supervisor) = persisted_compose_supervisor(&context, &state)? {
                for ((name, runtime), instance) in supervisor
                    .status_all()
                    .await?
                    .into_iter()
                    .zip(supervisor.instances())
                {
                    instances.push(serde_json::json!({
                        "name": name,
                        "member": instance.member,
                        "driver": instance.driver.name(),
                        "services": runtime.services,
                    }));
                }
            }
            instances.extend(native_instances);
            let mut data = serde_json::to_value(status).map_err(|error| {
                invalid_stack_state(format!("could not serialize stack status: {error}"))
            })?;
            data.as_object_mut()
                .expect("StackStatus serializes as an object")
                .insert("instances".to_owned(), serde_json::Value::Array(instances));
            output.data("stack status", &data)
        }
        StackCommand::Url(args) => {
            let environment =
                selected_environment(repository, args.environment.environment.as_deref(), false)
                    .await?;
            if let Some(record) = hosted_record_for(&context, &environment)? {
                // Dispatch on the record's own provider, never on a flag: the
                // read verbs take no `--runtime` precisely so an operator
                // cannot assert a provider the record contradicts. Daytona's
                // URLs are signed per call; Modal's are tunnels the launch
                // allocated and the record already holds.
                if record.provider == repobox_runtime_daytona::PROVIDER {
                    return hosted_daytona_url(output, &context, &environment, &record, &args)
                        .await;
                }
                let urls = hosted_url_map(&record);
                if let Some(binding) = args.binding.as_deref()
                    && !urls.contains_key(binding)
                {
                    return Err(StackErrorCode::UnknownBinding.error(format!(
                        "binding `{binding}` has no hosted URL; the hosted stack publishes {}",
                        urls.keys().cloned().collect::<Vec<_>>().join(", ")
                    )));
                }
                let filtered = urls
                    .iter()
                    .filter(|(name, _)| {
                        args.binding
                            .as_deref()
                            .is_none_or(|binding| binding == name.as_str())
                    })
                    .map(|(name, url)| (name.clone(), url.clone()))
                    .collect::<BTreeMap<_, _>>();
                // Additive keys on the existing `{environment, urls}` envelope
                // (ADR 0001 §5). `dev_login_url` is never one of them.
                return output.data(
                    "stack url",
                    &serde_json::json!({
                        "environment": environment,
                        "urls": filtered,
                        "gateway": record.gateway_url(),
                        "tunnels": record.tunnels,
                        "runtime": hosted_runtime_info_from_record(
                            &record,
                            HostedReadiness::NotChecked,
                        ),
                    }),
                );
            }
            let state_path = stack_state_path(&context, &environment);
            let state = with_stack_lock(&state_path, || read_stack_state(&state_path))?;
            let urls = state
                .status
                .bindings
                .iter()
                .filter(|row| {
                    args.binding
                        .as_deref()
                        .is_none_or(|binding| binding == row.binding.name)
                })
                .filter_map(|row| {
                    row.binding
                        .url
                        .as_ref()
                        .map(|url| (row.binding.name.clone(), url.clone()))
                })
                .collect::<BTreeMap<_, _>>();
            if let Some(binding) = args.binding
                && !state
                    .status
                    .bindings
                    .iter()
                    .any(|row| row.binding.name == binding)
            {
                return Err(StackErrorCode::UnknownBinding.error(format!(
                    "binding `{binding}` is not present in the persisted stack status"
                )));
            }
            output.data(
                "stack url",
                &serde_json::json!({"environment": environment, "urls": urls}),
            )
        }
        StackCommand::Logs(args) => {
            let environment =
                selected_environment(repository, args.environment.environment.as_deref(), false)
                    .await?;
            if let Some(record) = hosted_record_for(&context, &environment)? {
                return hosted_stack_logs(
                    output,
                    &context,
                    &environment,
                    &record,
                    &args,
                    cancellation,
                )
                .await;
            }
            let state_path = stack_state_path(&context, &environment);
            let state = with_stack_lock(&state_path, || read_stack_state(&state_path))?;
            let bindings = state
                .processes
                .iter()
                .filter(|process| {
                    process.native_control.is_some()
                        && args
                            .binding
                            .as_deref()
                            .is_none_or(|binding| binding == process.binding)
                })
                .map(|process| process.binding.clone())
                .collect::<Vec<_>>();
            for binding in &bindings {
                if let repobox_process::NativeControlResponse::Logs { records, .. } =
                    crate::app::native_control_request(
                        &state_path,
                        binding,
                        repobox_process::NativeControlRequest::Tail { count: args.tail },
                    )
                    .await?
                {
                    for record in records {
                        output.stream(
                            "native_log",
                            &serde_json::json!({
                                "binding": binding,
                                "stream": record.stream,
                                "sequence": record.sequence,
                                "line": record.line,
                            }),
                        )?;
                    }
                }
            }
            let native_exact = args.binding.is_some() && !bindings.is_empty();
            let compose = if native_exact {
                None
            } else {
                persisted_compose_supervisor(&context, &state)?
            };
            if let (Some(binding), Some(supervisor)) = (args.binding.as_deref(), compose.as_ref()) {
                validate_compose_runtime_target(&state, supervisor, binding)?;
            }
            if args.follow && bindings.len() + usize::from(compose.is_some()) > 1 {
                return Err(invalid_stack_state(
                    "log follow requires one exact binding when several runtime groups are running",
                ));
            }
            if args.follow && !bindings.is_empty() {
                let [binding] = bindings.as_slice() else {
                    return Err(invalid_stack_state(
                        "Native follow requires one exact binding when several are running",
                    ));
                };
                crate::app::stream_native_control_logs(output, &state_path, binding).await
            } else if let Some(supervisor) = compose {
                let mut logs = supervisor
                    .merged_logs(&RuntimeLogOptions {
                        service: args.binding,
                        follow: args.follow,
                        tail: args.tail,
                    })
                    .await?;
                loop {
                    tokio::select! {
                        line = logs.recv() => match line {
                            Some(Ok(line)) => output.stream("log", &line)?,
                            Some(Err(error)) => return Err(error),
                            None => return Ok(()),
                        },
                        () = cancellation.cancelled() => {
                            logs.cancel();
                            return cancellation.check();
                        },
                    }
                }
            } else if !bindings.is_empty() {
                Ok(())
            } else {
                Err(RepoboxError::new(
                    ErrorKind::NotFound,
                    "runtime_instance_not_found",
                    "the persisted stack has no matching log-capable runtime instance",
                )
                .with_suggestion("Run `repobox stack status --json` to inspect instances."))
            }
        }
        StackCommand::Sync(args) => {
            let environment =
                selected_environment(repository, args.environment.environment.as_deref(), false)
                    .await?;
            // Held for the whole read-change-write path, `--restart` included.
            let _reservation = hosted_write_reservation(&context, &environment)?;
            let (record_path, mut record) = daytona_sync_target(&context, &environment)?;
            refuse_sync_under_another_runtime(args.runtime, &record)?;
            let runtime = daytona_runtime(&context, &environment);
            // Polled rather than read off the record. The record is written at
            // launch and the control plane stops a sandbox after an idle hour
            // without telling anyone, so a sync that trusted it would upload
            // 46 MiB at a sandbox that is archived.
            let phase = runtime.sandbox_phase(&record).await?;
            if phase != repobox_runtime_daytona::SandboxPhase::Running {
                return Err(StackErrorCode::HostedSandboxStopped.error(format!(
                    "the Daytona sandbox `{name}` is `{phase}`, so there is nothing running to sync into; its filesystem and preview hostnames are intact",
                    name = record.sandbox_name,
                    phase = phase.as_str(),
                )));
            }
            let roots = hosted_sync_roots(&context, &record);
            // Checked BEFORE the upload, not after it: a checkout whose
            // supervisor writes no relaunch snippets cannot honour `--restart`,
            // and finding that out after 46 MiB is on the wire means an agent
            // that asked for a live edit gets a sync and a refusal instead.
            let contract = args
                .restart
                .then(|| ensure_restart_contract_for(&record, &roots.checkout))
                .transpose()?;
            let report = hosted_daytona_sync(
                output,
                &runtime,
                &mut record,
                &record_path,
                &roots,
                cli.dry_run,
            )
            .await?;
            let restarted = if args.restart && !cli.dry_run {
                let targets = restart_targets_for_sync(&report);
                if targets.is_empty() {
                    // Not a no-op worth hiding: every root was already at the
                    // synced commit, so nothing the sandbox serves can have
                    // changed, and restarting anyway would cost a rebuild to
                    // prove it.
                    output.stream(
                        "hosted_restart_skipped",
                        &serde_json::json!({
                            "reason": "no repository changed in this sync",
                            "unchanged": report.unchanged,
                            "start_contract": contract,
                        }),
                    )?;
                    Vec::new()
                } else {
                    run_hosted_daytona_restarts(
                        output,
                        &runtime,
                        &mut record,
                        &record_path,
                        &targets,
                        cancellation,
                    )
                    .await?
                }
            } else {
                Vec::new()
            };
            output.mutation(
                "stack sync",
                &sync_summary(&report, cli.dry_run, &restarted),
                if cli.dry_run {
                    "Sync plan composed; nothing was sent into the sandbox"
                } else {
                    "host worktrees staged into the Daytona sandbox"
                },
                Some(if args.restart {
                    "repobox stack sync --restart --runtime daytona".to_owned()
                } else {
                    "repobox stack sync --runtime daytona".to_owned()
                }),
                Some("re-stage the worktrees after another round of edits".to_owned()),
            )
        }
        StackCommand::Restart(args) => {
            let environment =
                selected_environment(repository, args.environment.environment.as_deref(), false)
                    .await?;
            // The hosted question is asked first and answered by the record:
            // Daytona restarts in place, Modal cannot, and a workspace with no
            // hosted record falls through to the local stack exactly as before.
            if let Some(record) = hosted_record_for(&context, &environment)?
                && record.provider == repobox_runtime_daytona::PROVIDER
            {
                return restart_hosted_daytona(
                    &context,
                    output,
                    cli,
                    &environment,
                    args.binding.as_deref(),
                    args.runtime,
                    cancellation,
                )
                .await;
            }
            refuse_hosted_restart(&context, &environment)?;
            let Some(binding) = args.binding.clone() else {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "cli_usage_error",
                    "`repobox stack restart` needs the name of the binding to restart on a local stack; only a Daytona sandbox has a default (`all`)",
                )
                .with_suggestion(
                    "Run `repobox stack status --json` for this environment's binding names, then `repobox stack restart BINDING`.",
                ));
            };
            let binding = binding.as_str();
            let state_path = stack_state_path(&context, &environment);
            let state = with_stack_lock(&state_path, || read_stack_state(&state_path))?;
            if state
                .processes
                .iter()
                .any(|process| process.binding == binding && process.native_control.is_some())
            {
                let _ = native_journal_view(&state_path, binding)?;
                if cli.dry_run {
                    return output.mutation(
                        "stack restart",
                        &serde_json::json!({"binding": binding, "restarted": false}),
                        "Native restart identity validated; no process was changed",
                        None,
                        None,
                    );
                }
                let response = crate::app::native_control_request(
                    &state_path,
                    binding,
                    repobox_process::NativeControlRequest::Restart,
                )
                .await?;
                return output.mutation(
                    "stack restart",
                    &serde_json::json!({"binding": binding, "restarted": true, "runtime": response}),
                    "Native workload restarted through its verified private endpoint",
                    Some(format!("repobox stack restart {binding}")),
                    Some("restart the same exact Native binding".to_owned()),
                );
            }
            let supervisor = persisted_compose_supervisor(&context, &state)?.ok_or_else(|| {
                RepoboxError::new(
                    ErrorKind::NotFound,
                    "runtime_instance_not_found",
                    "the persisted stack has no restartable Compose runtime instance",
                )
                .with_suggestion("Run `repobox stack status --json` to inspect instances.")
            })?;
            let instance = supervisor
                .instances()
                .first()
                .ok_or_else(|| invalid_stack_state("runtime supervisor is empty"))?;
            validate_compose_runtime_target(&state, &supervisor, binding)?;
            let service = (binding != instance.name).then_some(binding);
            if !cli.dry_run {
                supervisor.restart(&instance.name, service).await?;
            }
            output.mutation(
                "stack restart",
                &serde_json::json!({
                    "instance": instance.name,
                    "service": service,
                    "restarted": !cli.dry_run,
                }),
                if cli.dry_run {
                    "Compose restart validated; no process was changed"
                } else {
                    "runtime instance restarted"
                },
                Some(format!("repobox stack restart {binding}")),
                Some("restart the same runtime instance again".to_owned()),
            )
        }
        StackCommand::List(args) if !args.remote => {
            let environment =
                selected_environment(repository, args.environment.environment.as_deref(), false)
                    .await?;
            let state_path = stack_state_path(&context, &environment);
            let state = match fs::symlink_metadata(&state_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(invalid_stack_state(format!(
                        "could not inspect durable stack state {}: {error}",
                        state_path.display()
                    )));
                }
                Ok(_) => with_stack_lock(&state_path, || read_stack_state_if_present(&state_path))?,
            };
            let local_running = match state {
                None => false,
                Some(state) => local_stack_is_running(&context, &state).await?,
            };
            // A hosted launch never writes `stack/state.json`, so reading only
            // that file reported `running: false` for a live, billed sandbox.
            // `list` stays a cheap local read: it never probes the network, so
            // the hosted runtime it reports is `readiness: not_checked`.
            let hosted = hosted_record_for(&context, &environment)?;
            let runtime = hosted
                .as_ref()
                .map(|record| hosted_runtime_info_from_record(record, HostedReadiness::NotChecked));
            output.data(
                "stack list",
                &StackList {
                    workspace: context.config.workspace.name.clone(),
                    environment,
                    running: local_running || hosted.is_some(),
                    runtime,
                },
            )
        }
        other => {
            let verb = match other {
                StackCommand::List(_) => "list",
                StackCommand::Prune(_) => "prune",
                StackCommand::Up(_)
                | StackCommand::Down(_)
                | StackCommand::Status(_)
                | StackCommand::Url(_)
                | StackCommand::Exec(_)
                | StackCommand::Logs(_)
                | StackCommand::Sync(_)
                | StackCommand::Restart(_) => {
                    unreachable!()
                }
            };
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "stack_not_implemented",
                format!("`repobox stack {verb}` is not implemented yet"),
            )
            .with_suggestion("Track the sandboxed-stacks rollout; lifecycle verbs land in P1B-9."))
        }
    }
}

fn validate_compose_runtime_target(
    state: &PersistedStackState,
    supervisor: &RuntimeSupervisor,
    target: &str,
) -> Result<()> {
    let group = supervisor
        .instances()
        .first()
        .ok_or_else(|| invalid_stack_state("runtime supervisor is empty"))?;
    let known_service = state.status.bindings.iter().any(|row| {
        row.binding.name == target
            && row.binding.kind == BindingKind::State
            && row.binding.mode == BindingMode::Local
    });
    if target == group.name || known_service {
        Ok(())
    } else {
        Err(StackErrorCode::RuntimeInstanceNotFound.error(format!(
            "runtime instance or service `{target}` was not found"
        )))
    }
}

#[cfg(test)]
mod tests {

    /// Which services a restart touches, and how a sync decides.
    mod restart_targets {
        use repobox_runtime_daytona::RestartTarget;
        use repobox_runtime_daytona::sync::{SyncReport, SyncedRepo};
        use repobox_runtime_hosted::bundle::BundleShape;

        use super::super::{restart_target_for, restart_targets_for_sync};

        fn report(applied: &[&str], unchanged: &[&str]) -> SyncReport {
            SyncReport {
                applied: applied
                    .iter()
                    .map(|name| SyncedRepo {
                        name: (*name).to_owned(),
                        head: "0".repeat(40),
                        mode: "fetch".to_owned(),
                        shape: BundleShape::Thin,
                        bytes: 1,
                        elapsed_ms: 1,
                        retried_standalone: false,
                    })
                    .collect(),
                unchanged: unchanged.iter().map(|name| (*name).to_owned()).collect(),
                synced_commits: std::collections::BTreeMap::new(),
                npmrc_uploaded: false,
            }
        }

        #[test]
        fn a_frontend_only_sync_restarts_only_the_frontend() {
            assert_eq!(
                restart_targets_for_sync(&report(&["neura-frontend"], &["platform"])),
                vec![RestartTarget::Frontend]
            );
        }

        #[test]
        fn the_checkout_and_the_harness_restart_one_pair_not_two() {
            // Both feed the single Python environment the api and the worker
            // share, so a sync that changed both must not restart either of
            // them twice — and must never restart one of the pair alone, which
            // would leave two revisions of the same modules live.
            assert_eq!(
                restart_targets_for_sync(&report(&["platform", "neura-harness"], &[])),
                vec![RestartTarget::Api, RestartTarget::Worker]
            );
        }

        #[test]
        fn the_order_is_the_order_the_supervisor_starts_them() {
            assert_eq!(
                restart_targets_for_sync(&report(
                    &["neura-frontend", "platform"],
                    &["neura-harness"]
                )),
                vec![
                    RestartTarget::Api,
                    RestartTarget::Worker,
                    RestartTarget::Frontend
                ],
                "the frontend is last: its rebuild is the long pole, and the api it talks to should already be back"
            );
        }

        #[test]
        fn a_sync_that_changed_nothing_restarts_nothing() {
            assert!(
                restart_targets_for_sync(&report(
                    &[],
                    &["platform", "neura-frontend", "neura-harness"]
                ))
                .is_empty(),
                "a root already at the synced commit cannot have changed what the sandbox serves"
            );
        }

        #[test]
        fn an_omitted_service_is_every_service() {
            assert_eq!(restart_target_for(None).unwrap(), RestartTarget::All);
        }

        #[test]
        fn an_unknown_service_is_refused_by_name_and_lists_the_four() {
            let error = restart_target_for(Some("frontned")).unwrap_err();
            assert_eq!(error.code, "cli_usage_error");
            assert!(error.message.contains("frontned"), "{}", error.message);
            for token in RestartTarget::TOKENS {
                assert!(error.message.contains(token), "{}", error.message);
            }
        }
    }
    /// The signed-URL view `stack url` prints for a Daytona record, and the
    /// posture that decides which of the two URLs is the usable one.
    mod daytona_preview_urls {
        use chrono::Utc;
        use repobox_runtime_daytona::{Preview, PreviewSet};
        use repobox_runtime_hosted::record::HostedRecord;

        use super::super::{daytona_preview_ports, daytona_url_map};

        fn preview(port: u16) -> Preview {
            Preview {
                port,
                host: format!("https://{port}-8f015889-deae-4ddf.daytonaproxy01.net"),
                signed_url: format!("https://{port}-keqlywzv2o75uzyl.daytonaproxy01.net"),
                expires_at: Utc::now(),
            }
        }

        fn set(public: bool, ports: &[u16]) -> PreviewSet {
            PreviewSet {
                previews: ports.iter().copied().map(preview).collect(),
                public,
                expires_in_seconds: 3_600,
            }
        }

        /// A private sandbox publishes the SIGNED URL: the stable host answers
        /// 401 bare, so printing it as though it were openable is a link that
        /// fails with no diagnosis.
        #[test]
        fn a_private_sandbox_publishes_the_signed_url() {
            let urls = daytona_url_map(&set(false, &[8080, 9000]));
            assert_eq!(
                urls["web"],
                "https://8080-keqlywzv2o75uzyl.daytonaproxy01.net/"
            );
            assert_eq!(
                urls["api"],
                "https://8080-keqlywzv2o75uzyl.daytonaproxy01.net/api-backend/"
            );
            assert_eq!(
                urls["health"],
                "https://8080-keqlywzv2o75uzyl.daytonaproxy01.net/api-health"
            );
            assert_eq!(
                urls["minio"],
                "https://9000-keqlywzv2o75uzyl.daytonaproxy01.net/"
            );
        }

        /// A `--public` sandbox publishes the STABLE host, which is usable bare
        /// and does not expire — the value a bookmark should hold.
        #[test]
        fn a_public_sandbox_publishes_the_bare_stable_host() {
            let urls = daytona_url_map(&set(true, &[8080]));
            assert_eq!(
                urls["web"],
                "https://8080-8f015889-deae-4ddf.daytonaproxy01.net/"
            );
            assert!(!urls["web"].contains("keqlywzv2o75uzyl"));
        }

        /// A port with no binding name of its own is still published: a launch
        /// that opened a port an agent asked for has to give back its URL.
        #[test]
        fn an_unnamed_port_is_published_rather_than_dropped() {
            let urls = daytona_url_map(&set(false, &[6080]));
            assert_eq!(
                urls["port-6080"],
                "https://6080-keqlywzv2o75uzyl.daytonaproxy01.net/"
            );
        }

        /// The ports come off the record, because a record written by a build
        /// that published a different set describes a sandbox that really has
        /// those ports — and signing a port nothing listens on is the failure
        /// the desktop probe exists to prevent.
        #[test]
        fn the_ports_signed_are_the_ports_the_launch_recorded() {
            let mut record = HostedRecord::reservation_for(
                "daytona",
                "rbx-1",
                uuid::Uuid::nil(),
                "feature/demo",
            );
            assert_eq!(daytona_preview_ports(&record), vec![8080, 9000]);
            record.ports = vec![8080, 9000, 6080];
            assert_eq!(daytona_preview_ports(&record), vec![8080, 9000, 6080]);
        }

        /// `--desktop` publishes exactly one binding, and it carries the
        /// entry path: the preview root is websockify's directory listing of
        /// the noVNC install tree, so an operator handed the bare origin sees
        /// a file index and concludes the desktop is broken.
        #[test]
        fn the_desktop_binding_carries_the_vnc_html_entry_path() {
            use super::super::daytona_desktop_url_map;

            let urls = daytona_desktop_url_map(&set(false, &[6080]), 6080);
            assert_eq!(urls.len(), 1, "--desktop narrows to one URL");
            assert_eq!(
                urls["desktop"],
                "https://6080-keqlywzv2o75uzyl.daytonaproxy01.net/vnc.html?autoconnect=1&resize=remote"
            );
            // A port that was never signed publishes nothing rather than a URL
            // assembled from a port nobody probed.
            assert!(daytona_desktop_url_map(&set(false, &[8080]), 6080).is_empty());
        }

        /// The record is the one place a token would become durable, and it
        /// must never hold one: the standard token rotates on every stop/start
        /// and a signed one expires, so either would read as current while
        /// being dead — and the standard one is shell access besides.
        #[test]
        fn a_serialized_record_carries_hostnames_and_no_credential() {
            let mut record = HostedRecord::reservation_for(
                "daytona",
                "rbx-1",
                uuid::Uuid::nil(),
                "feature/demo",
            );
            record.sandbox_id = Some("sb-1".to_owned());
            record.preview_hosts.insert(
                "8080".to_owned(),
                "https://8080-8f015889-deae-4ddf.daytonaproxy01.net".to_owned(),
            );
            let json = serde_json::to_string(&record).expect("a record serializes");
            for forbidden in ["token", "signed_url", "keqlywzv2o75uzyl"] {
                assert!(
                    !json.contains(forbidden),
                    "`{forbidden}` must not be storable on a launch record: {json}"
                );
            }
        }
    }

    /// platform#250 follow-up: the recovery a failed launch names must be safe
    /// as well as runnable. `--force` walks every record in the environment, so
    /// naming it when a *replacement* launch holds the checkout would terminate
    /// that launch's live sandbox.
    mod checkout_release_clause {
        use super::super::checkout_release_clause;

        #[test]
        fn a_released_lock_invites_a_relaunch() {
            let clause = checkout_release_clause(false, "released", "feature/modal");
            assert!(clause.contains("was released"), "{clause}");
            assert!(clause.contains("repobox stack up"), "{clause}");
            assert!(!clause.contains("--force"), "{clause}");
        }

        #[test]
        fn a_superseded_lock_never_invites_a_forced_teardown() {
            let clause = checkout_release_clause(true, "superseded", "feature/modal");
            assert!(
                !clause.contains("run `repobox stack down"),
                "a newer launch owns this checkout; forcing its teardown kills a \
                 live sandbox: {clause}"
            );
            assert!(
                clause.contains("repobox stack prune"),
                "it must still name how this launch's own record gets reaped: {clause}"
            );
        }

        /// `unrecorded` is the pre-`checkout_lock` record: this launch cannot
        /// prove the held lock is its own, so it fails safe the same way.
        #[test]
        fn a_lock_this_launch_cannot_name_is_left_alone() {
            let clause = checkout_release_clause(true, "unrecorded", "feature/modal");
            assert!(!clause.contains("run `repobox stack down"), "{clause}");
        }

        /// The one case `--force` is right: the lock *was* resolved as this
        /// launch's own and the unlink itself errored.
        #[test]
        fn a_failed_removal_names_the_forced_teardown_it_needs() {
            let clause =
                checkout_release_clause(true, "failed:hosted_record_permission", "feature/modal");
            assert!(
                clause.contains("repobox stack down --environment feature/modal --force"),
                "{clause}"
            );
            assert!(clause.contains("hosted_record_permission"), "{clause}");
        }
    }

    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::future::Future;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    #[cfg(unix)]
    use std::process::{Child, Command};
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use repobox_core::config::RepoboxConfig;
    use repobox_core::output::SuccessEnvelope;
    use repobox_core::paths::RepoboxPaths;
    use repobox_core::provider::{
        Branch, CreateBranchRequest, Database, DatabaseProvider, ObservedBranch,
        ObservedBranchListing, ProviderCapabilities,
    };
    use repobox_core::stack::{
        BindingHealth, BindingKind, BindingMode, EnvLayer, GuardApplication, GuardCode,
        IsolationPlan, ModeSource, StackBinding, StackList, StackStatus,
    };
    use repobox_core::stack_errors::StackErrorCode;
    use repobox_core::workspace::{
        BindingMode as WorkspaceBindingMode, BindingRole, EnvValueConfig, GeneratedSecretConfig,
        ImageBindingConfig, StateEnvBinding, StateLocalConfig, WorkspaceConfig,
    };
    use repobox_core::{ErrorKind, RepoboxError, Result};
    use tempfile::tempdir;
    use url::Url;

    use crate::cli::{Cli, ColorChoice, StackCommand, StackPruneArgs};
    use crate::environment::OperationCancellation;
    use crate::output::Output;
    use crate::stamp::{StampIdentity, StampRequest, StampRunner};

    #[cfg(unix)]
    const PROCESS_GROUP_TEST_DEADLINE: Duration = Duration::from_secs(5);

    /// What a peer does with a fresh connection, which is the only signal that
    /// separates a listening socket from a serving one.
    enum PeerBehaviour {
        Hold,
        Greet,
        HangUp,
    }

    /// Bind a loopback port and answer every connection the given way, until the
    /// returned guard is dropped.
    async fn peer_on_loopback(behaviour: PeerBehaviour) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback probe peer");
        let port = listener.local_addr().expect("probe peer address").port();
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                match behaviour {
                    PeerBehaviour::Hold => held.push(stream),
                    PeerBehaviour::Greet => {
                        use tokio::io::AsyncWriteExt as _;
                        let _ = stream.write_all(b"INFO {}\r\n").await;
                        held.push(stream);
                    }
                    PeerBehaviour::HangUp => drop(stream),
                }
            }
        });
        (port, task)
    }

    #[tokio::test]
    async fn a_peer_that_hangs_up_at_once_is_not_ready_however_fast_it_accepts() {
        // Docker's userland proxy accepts on a published port before the
        // container serves, so "connect succeeded" is not readiness. Only
        // whether the peer keeps the connection separates the two.
        let (holding, hold_task) = peer_on_loopback(PeerBehaviour::Hold).await;
        let (greeting, greet_task) = peer_on_loopback(PeerBehaviour::Greet).await;
        let (hanging_up, hangup_task) = peer_on_loopback(PeerBehaviour::HangUp).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(super::local_state_holds_connection(holding, deadline).await);
        assert!(super::local_state_holds_connection(greeting, deadline).await);
        assert!(!super::local_state_holds_connection(hanging_up, deadline).await);

        for task in [hold_task, greet_task, hangup_task] {
            task.abort();
        }
    }

    #[tokio::test]
    async fn an_unbound_port_is_never_ready() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(!super::local_state_holds_connection(port, deadline).await);
    }

    /// A port whose handshake never completes, which is what a published
    /// container port looks like when packets to it are dropped rather than
    /// refused.
    ///
    /// Built by saturating a listener's accept queue and never accepting, so
    /// further connection attempts are silently discarded. Where a platform
    /// refuses instead of dropping, the tests using this still hold: they assert
    /// an upper bound on how long the wait takes, and a refusal only reaches
    /// that bound sooner.
    async fn wedged_port() -> (u16, Vec<tokio::task::JoinHandle<()>>) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind wedged listener");
        let port = listener.local_addr().expect("wedged address").port();
        let mut fillers = Vec::new();
        for _ in 0..256 {
            fillers.push(tokio::spawn(async move {
                if let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                    // Hold the slot for the life of the test; dropping it here
                    // would drain the queue and un-wedge the port.
                    std::future::pending::<()>().await;
                    drop(stream);
                }
            }));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        // The listener is moved into the returned guard set so it outlives the
        // probe; accepting is what we are deliberately never doing.
        fillers.push(tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(listener);
        }));
        (port, fillers)
    }

    /// Without a bound on the connect itself, this waits for the operating
    /// system to abandon the handshake -- about two minutes on Linux -- and the
    /// caller's budget means nothing.
    #[tokio::test]
    async fn a_connect_that_never_completes_cannot_outlast_the_budget() {
        let (port, fillers) = wedged_port().await;

        let waited = tokio::time::timeout(
            Duration::from_secs(5),
            super::await_port_ready(
                "postgres",
                port,
                Duration::from_millis(500),
                &OperationCancellation::default(),
            ),
        )
        .await
        .expect("the wait must respect its own budget, not the OS connect timeout");

        let error = waited.expect_err("a wedged port is never ready");
        assert_eq!(error.code, "local_state_not_ready");
        for task in fillers {
            task.abort();
        }
    }

    /// Cancellation has to interrupt the connect, not merely be noticed between
    /// attempts: a wedged port spends the entire budget inside one connect.
    #[tokio::test]
    async fn a_wait_on_a_wedged_port_is_interrupted_by_cancellation() {
        let (port, fillers) = wedged_port().await;
        let cancellation = OperationCancellation::default();
        let trigger = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            trigger.cancel();
        });

        let waited = tokio::time::timeout(
            Duration::from_secs(5),
            super::await_port_ready("postgres", port, Duration::from_mins(1), &cancellation),
        )
        .await
        .expect("cancellation must not wait out the budget");

        let error = waited.expect_err("a cancelled wait does not succeed");
        assert_eq!(error.code, "operation_interrupted", "{}", error.message);
        for task in fillers {
            task.abort();
        }
    }

    #[tokio::test]
    async fn a_state_that_never_answers_times_out_naming_itself_and_its_port() {
        let (port, task) = peer_on_loopback(PeerBehaviour::HangUp).await;

        let error = super::await_port_ready(
            "postgres",
            port,
            Duration::from_millis(200),
            &OperationCancellation::default(),
        )
        .await
        .expect_err("a peer that only ever hangs up must time out");

        assert_eq!(error.code, "local_state_not_ready");
        assert_eq!(error.kind, ErrorKind::Runtime);
        assert!(
            error.message.contains("`postgres`") && error.message.contains(&format!("{port}")),
            "{}",
            error.message
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_state_that_starts_answering_late_is_waited_for_rather_than_refused() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        // Hang up on the first connections the way a still-initializing server
        // does, then start holding them.
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            let mut refused = 0;
            while let Ok((stream, _)) = listener.accept().await {
                if refused < 3 {
                    refused += 1;
                    drop(stream);
                } else {
                    held.push(stream);
                }
            }
        });

        super::await_port_ready(
            "redis",
            port,
            Duration::from_secs(5),
            &OperationCancellation::default(),
        )
        .await
        .expect("a late but eventual answer must be waited for");
        task.abort();
    }

    #[cfg(unix)]
    struct TestProcessGroup {
        leader: Option<TestProcessChild>,
        descendant: Option<TestProcessChild>,
        id: i32,
    }

    #[cfg(unix)]
    struct TestProcessChild {
        child: Child,
        pid: u32,
        start_identity: Option<String>,
        description: &'static str,
    }

    #[cfg(unix)]
    impl TestProcessGroup {
        fn spawn(leader_ready_marker: &Path, descendant_ready_marker: &Path) -> Self {
            use std::os::unix::process::CommandExt;

            let mut leader_command = Command::new("sh");
            leader_command
                .arg("-c")
                .arg("trap 'exit 0' TERM; : > \"$1\"; while :; do sleep 1; done")
                .arg("sh")
                .arg(leader_ready_marker)
                .process_group(0);
            let leader = leader_command
                .spawn()
                .expect("spawn isolated process-group leader");
            let id = i32::try_from(leader.id()).expect("leader pid fits i32");
            let mut group = Self {
                leader: Some(TestProcessChild::unverified(leader, "process-group leader")),
                descendant: None,
                id,
            };
            group.capture_child_identity(true);

            let mut descendant_command = Command::new("sh");
            descendant_command
                .arg("-c")
                .arg("trap '' TERM; : > \"$1\"; while :; do sleep 1; done")
                .arg("sh")
                .arg(descendant_ready_marker)
                .process_group(id);
            let descendant = descendant_command
                .spawn()
                .expect("spawn descendant in isolated process group");
            group.descendant = Some(TestProcessChild::unverified(
                descendant,
                "process-group descendant",
            ));
            group.capture_child_identity(false);
            group
        }

        fn capture_child_identity(&mut self, leader: bool) {
            let group_id = self.id;
            let owned = if leader {
                self.leader
                    .as_mut()
                    .expect("leader is guard-owned before inspection")
            } else {
                self.descendant
                    .as_mut()
                    .expect("descendant is guard-owned before inspection")
            };
            let observed_group = nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(
                i32::try_from(owned.pid).expect("child pid fits i32"),
            )))
            .expect("inspect owned child process group")
            .as_raw();
            assert_eq!(
                observed_group, group_id,
                "{} joined another group",
                owned.description
            );
            owned.start_identity = Some(
                super::process_start_identity(owned.pid)
                    .expect("capture owned child start identity"),
            );
        }

        fn wait_until_ready(ready_marker: &Path, description: &str) {
            let deadline = Instant::now() + PROCESS_GROUP_TEST_DEADLINE;
            loop {
                if ready_marker.exists() {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{description} did not install its signal disposition"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn signal_group(&self, signal: nix::sys::signal::Signal) {
            self.assert_signal_authority();
            super::signal_process_group(self.id, signal)
                .expect("signal exact isolated process group");
        }

        fn signal_leader(&self, signal: nix::sys::signal::Signal) {
            self.assert_child_identity(self.leader.as_ref().expect("leader remains owned"));
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(self.id), signal)
                .expect("signal exact process-group leader");
        }

        fn wait_for_leader(&mut self) -> std::process::ExitStatus {
            Self::wait_for_child(&mut self.leader, "process-group leader")
        }

        fn wait_for_descendant(&mut self) -> std::process::ExitStatus {
            Self::wait_for_child(&mut self.descendant, "process-group descendant")
        }

        fn wait_for_child(
            child: &mut Option<TestProcessChild>,
            expected_description: &str,
        ) -> std::process::ExitStatus {
            let deadline = Instant::now() + PROCESS_GROUP_TEST_DEADLINE;
            loop {
                let owned = child
                    .as_mut()
                    .expect("process-group child has not been reaped");
                assert_eq!(owned.description, expected_description);
                let status = owned
                    .child
                    .try_wait()
                    .unwrap_or_else(|error| panic!("inspect {}: {error}", owned.description));
                if let Some(status) = status {
                    *child = None;
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "{expected_description} did not exit before deadline"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn assert_group_is_alive(&self) {
            assert!(
                super::process_group_is_alive(self.id).expect("inspect isolated process group"),
                "missing leader was mistaken for an empty process group"
            );
        }

        fn cleanup(&mut self) {
            self.signal_group(nix::sys::signal::Signal::SIGKILL);

            if self.leader.is_some() {
                let _ = self.wait_for_leader();
            }
            if self.descendant.is_some() {
                let _ = self.wait_for_descendant();
            }
            self.wait_for_group_absence();
        }

        fn assert_signal_authority(&self) {
            let mut any_member = false;
            for owned in [&self.leader, &self.descendant].into_iter().flatten() {
                any_member = true;
                self.assert_child_identity(owned);
            }
            assert!(
                any_member,
                "no owned process remains to authorize group signaling"
            );
        }

        fn assert_child_identity(&self, owned: &TestProcessChild) {
            let expected_identity = owned
                .start_identity
                .as_deref()
                .expect("owned child identity was captured");
            let observed_identity = super::observed_process_start_identity(owned.pid)
                .expect("inspect owned child start identity");
            assert_eq!(
                observed_identity.as_deref(),
                Some(expected_identity),
                "{} identity changed before signaling",
                owned.description
            );
            let observed_group = nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(
                i32::try_from(owned.pid).expect("child pid fits i32"),
            )))
            .expect("inspect owned child process group")
            .as_raw();
            assert_eq!(
                observed_group, self.id,
                "{} left the isolated process group",
                owned.description
            );
        }

        fn can_signal_group_in_drop(&self) -> bool {
            let mut owned_members = 0;
            let identities_match =
                [&self.leader, &self.descendant]
                    .into_iter()
                    .flatten()
                    .all(|owned| {
                        owned_members += 1;
                        super::observed_process_start_identity(owned.pid)
                            .ok()
                            .flatten()
                            .as_deref()
                            == owned.start_identity.as_deref()
                            && owned.start_identity.is_some()
                            && nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(
                                i32::try_from(owned.pid).expect("child pid fits i32"),
                            )))
                            .is_ok_and(|group| group.as_raw() == self.id)
                    });
            owned_members > 0 && identities_match
        }

        fn wait_for_group_absence(&self) {
            let deadline = Instant::now() + PROCESS_GROUP_TEST_DEADLINE;
            loop {
                match nix::sys::signal::kill(nix::unistd::Pid::from_raw(-self.id), None) {
                    Err(nix::errno::Errno::ESRCH) => break,
                    Ok(()) | Err(nix::errno::Errno::EPERM) => {
                        assert!(
                            Instant::now() < deadline,
                            "isolated process group survived SIGKILL"
                        );
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("inspect isolated process group during cleanup: {error}"),
                }
            }
        }
    }

    #[cfg(unix)]
    impl Drop for TestProcessGroup {
        fn drop(&mut self) {
            if self.can_signal_group_in_drop() {
                let _ = super::signal_process_group(self.id, nix::sys::signal::Signal::SIGKILL);
            }

            for owned in [&mut self.leader, &mut self.descendant]
                .into_iter()
                .flatten()
            {
                // `Child` retains exclusive wait ownership, so its PID cannot be
                // recycled before this handle is reaped. This remains safe even
                // when fresh identity inspection is unavailable during unwinding.
                let _ = owned.child.kill();
            }

            for child in [&mut self.leader, &mut self.descendant] {
                let deadline = Instant::now() + PROCESS_GROUP_TEST_DEADLINE;
                while Instant::now() < deadline {
                    match child.as_mut().map(|owned| owned.child.try_wait()) {
                        None | Some(Ok(Some(_)) | Err(_)) => break,
                        Some(Ok(None)) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            }

            let deadline = Instant::now() + PROCESS_GROUP_TEST_DEADLINE;
            while Instant::now() < deadline {
                match nix::sys::signal::kill(nix::unistd::Pid::from_raw(-self.id), None) {
                    Err(nix::errno::Errno::ESRCH) => break,
                    Ok(()) | Err(nix::errno::Errno::EPERM) => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            }
        }
    }

    #[cfg(unix)]
    impl TestProcessChild {
        fn unverified(child: Child, description: &'static str) -> Self {
            Self {
                pid: child.id(),
                child,
                start_identity: None,
                description,
            }
        }
    }

    #[derive(Default)]
    struct FakeProviderState {
        listing: Option<ObservedBranchListing>,
        current: BTreeMap<String, ObservedBranch>,
        list_calls: usize,
        get_calls: usize,
        direct_url_calls: usize,
        delete_calls: usize,
        events: Vec<&'static str>,
        cancel_on_delete: Option<OperationCancellation>,
        delete_returns_not_found: bool,
    }

    #[derive(Clone, Default)]
    struct FakeProvider(Arc<Mutex<FakeProviderState>>);

    impl FakeProvider {
        fn with_listing(listing: ObservedBranchListing) -> Self {
            let current = listing
                .branches
                .iter()
                .cloned()
                .map(|branch| {
                    (
                        branch.id.clone(),
                        ObservedBranch {
                            branch,
                            observed_at: listing.observed_at,
                        },
                    )
                })
                .collect();
            Self(Arc::new(Mutex::new(FakeProviderState {
                listing: Some(listing),
                current,
                ..FakeProviderState::default()
            })))
        }
    }

    #[async_trait]
    impl DatabaseProvider for FakeProvider {
        fn name(&self) -> &'static str {
            "fake-xata"
        }

        async fn validate_auth(&self) -> Result<ProviderCapabilities> {
            Ok(ProviderCapabilities::default())
        }

        async fn list_databases(&self, _organization: &str) -> Result<Vec<Database>> {
            unreachable!("not used by remote prune tests")
        }

        async fn list_branches(&self, _organization: &str, _database: &str) -> Result<Vec<Branch>> {
            unreachable!("observed listing is required")
        }

        async fn get_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
        ) -> Result<Branch> {
            unreachable!("immutable observed reads are required")
        }

        async fn create_branch(&self, _request: &CreateBranchRequest) -> Result<Branch> {
            unreachable!("not used by remote prune tests")
        }

        async fn rename_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
            _new_name: &str,
        ) -> Result<Branch> {
            unreachable!("not used by remote prune tests")
        }

        async fn delete_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
        ) -> Result<()> {
            unreachable!("immutable deletes are required")
        }

        async fn list_observed_branches(
            &self,
            _organization: &str,
            _database: &str,
        ) -> Result<ObservedBranchListing> {
            let mut state = self.0.lock().unwrap();
            state.list_calls += 1;
            state.events.push("list");
            state.listing.clone().ok_or_else(|| {
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "missing_fake_listing",
                    "missing listing",
                )
            })
        }

        async fn get_observed_branch(
            &self,
            _organization: &str,
            _database: &str,
            branch_id: &str,
        ) -> Result<ObservedBranch> {
            let mut state = self.0.lock().unwrap();
            state.get_calls += 1;
            state.events.push("get");
            state.current.get(branch_id).cloned().ok_or_else(|| {
                RepoboxError::new(ErrorKind::NotFound, "branch_not_found", "branch not found")
            })
        }

        async fn delete_branch_by_id(
            &self,
            _organization: &str,
            _database: &str,
            branch_id: &str,
        ) -> Result<()> {
            let mut state = self.0.lock().unwrap();
            state.delete_calls += 1;
            state.events.push("delete");
            let result = state.current.remove(branch_id).map(|_| ()).ok_or_else(|| {
                RepoboxError::new(ErrorKind::NotFound, "branch_not_found", "branch not found")
            });
            if let Some(cancellation) = state.cancel_on_delete.take() {
                cancellation.cancel();
            }
            if state.delete_returns_not_found {
                return Err(RepoboxError::new(
                    ErrorKind::NotFound,
                    "branch_not_found",
                    "injected ambiguous delete response",
                ));
            }
            result
        }

        async fn direct_connection_url(
            &self,
            _organization: &str,
            _database: &str,
            branch: &str,
        ) -> Result<Url> {
            let mut state = self.0.lock().unwrap();
            state.direct_url_calls += 1;
            state.events.push("direct_url");
            Url::parse(&format!("postgresql://localhost/test?branch={branch}")).map_err(|error| {
                RepoboxError::new(ErrorKind::Runtime, "fake_url", error.to_string())
            })
        }
    }

    struct FakeStampRunner {
        identity: StampIdentity,
        inspect_calls: Arc<Mutex<usize>>,
        failure: Option<&'static str>,
    }

    impl StampRunner for FakeStampRunner {
        fn write<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _request: &'a StampRequest,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async { unreachable!("not used by remote prune tests") })
        }

        fn verify<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _request: &'a StampRequest,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async { unreachable!("not used by remote prune tests") })
        }

        fn runtime_role<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _request: &'a StampRequest,
            _role: &'a str,
            _password: &'a str,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = Result<Url>> + Send + 'a>> {
            Box::pin(async { unreachable!("not used by remote prune tests") })
        }

        fn inspect<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = Result<StampIdentity>> + Send + 'a>> {
            Box::pin(async move {
                *self.inspect_calls.lock().unwrap() += 1;
                if let Some(code) = self.failure {
                    return Err(RepoboxError::new(
                        ErrorKind::Runtime,
                        code,
                        "injected stamp rejection",
                    ));
                }
                Ok(self.identity.clone())
            })
        }
    }

    fn observed_branch(name: &str, created_at: chrono::DateTime<chrono::Utc>) -> ObservedBranch {
        ObservedBranch {
            branch: repobox_core::provider::Branch {
                id: format!("id-{name}"),
                name: name.to_owned(),
                state: "ready".to_owned(),
                ready: true,
                production: false,
                created_at,
            },
            observed_at: created_at + chrono::Duration::hours(73),
        }
    }

    fn prune_checkpoint(
        branch: &ObservedBranch,
        phase: super::PrunePhase,
    ) -> super::PruneCheckpoint {
        super::PruneCheckpoint {
            phase,
            branch_id: branch.branch.id.clone(),
            branch: branch.branch.name.clone(),
            created_at: branch.branch.created_at,
            observed_at: branch.observed_at,
            reason: "test".to_owned(),
        }
    }

    fn remote_fixture(
        root: &Path,
        environment: &str,
    ) -> (RepoboxConfig, RepoboxPaths, ObservedBranch, FakeStampRunner) {
        let config = RepoboxConfig::from_yaml(
            r#"
version: 1
project:
  id: 018f2c9a-1234-7123-8123-123456789abc
  name: demo
runtime:
  driver: native
  native: { command: ["true"] }
services:
  primary:
    kind: postgres
    primary: true
    local: {}
    remote: { provider: xata, organization: acme, project: prj_demo, base_branch: preprod }
    env: { pooled: DATABASE_URL, direct: DIRECT_DATABASE_URL }
"#,
        )
        .unwrap();
        let branch_name =
            super::provider_branch_name(config.project.id, environment).expect("branch name");
        let created_at = chrono::Utc::now() - chrono::Duration::hours(100);
        let branch = observed_branch(&branch_name, created_at);
        let stamp = FakeStampRunner {
            identity: StampIdentity {
                project_id: config.project.id,
                environment: environment.to_owned(),
                provider: "xata".to_owned(),
                organization: "acme".to_owned(),
                database_name: "prj_demo".to_owned(),
                branch: branch_name,
                namespace: super::namespace_prefix(config.project.id, environment).unwrap(),
                source_branch: environment.to_owned(),
            },
            inspect_calls: Arc::new(Mutex::new(0)),
            failure: None,
        };
        let paths = RepoboxPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        };
        (config, paths, branch, stamp)
    }

    fn prune_cli(dry_run: bool) -> Cli {
        Cli {
            dry_run,
            json: false,
            yes: true,
            no_input: true,
            repo: None,
            color: ColorChoice::Never,
            command: None,
        }
    }

    /// What every posture puts on the envelope. The keys are the contract an
    /// agent branches on, and the reporting is the whole of the per-provider
    /// behaviour: a surface that answered is in `providers`, and one that was
    /// not consulted is in `skipped_providers` with the names that would have
    /// reached it.
    #[test]
    fn every_credential_posture_reports_which_surfaces_answered_and_which_did_not() {
        for (modal, xata, providers, skipped) in [
            (true, true, vec!["modal", "xata"], vec![]),
            (true, false, vec!["modal"], vec!["xata"]),
            (false, true, vec!["xata"], vec!["modal"]),
            (false, false, vec![], vec!["modal", "xata"]),
        ] {
            assert_eq!(
                super::reachable_providers(modal, xata),
                providers,
                "modal {modal}, xata {xata}"
            );
            assert_eq!(
                super::skipped_providers(modal, xata)
                    .iter()
                    .map(|entry| entry.provider)
                    .collect::<Vec<_>>(),
                skipped,
                "modal {modal}, xata {xata}"
            );
        }

        let names = super::skipped_providers(false, false)
            .into_iter()
            .map(|entry| (entry.provider, entry.code, entry.missing))
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![
                (
                    "modal",
                    "modal_credentials_missing".to_owned(),
                    vec!["MODAL_TOKEN_ID", "MODAL_TOKEN_SECRET", "~/.modal.toml"]
                ),
                (
                    "xata",
                    "xata_api_key_missing".to_owned(),
                    vec!["REPOBOX_XATA_API_KEY", "XATA_API_KEY"]
                ),
            ],
            "an operator has to be able to read which name to set from the envelope alone"
        );
    }

    /// A posture with no Modal credential claims no hosted surface at all —
    /// `null`, not an empty list, which would say "this machine has no
    /// sandboxes" on the strength of a question never asked.
    #[test]
    fn a_modal_less_posture_reports_no_hosted_surface_rather_than_an_empty_one() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RepoboxPaths {
            config_dir: temp.path().join("config"),
            state_dir: temp.path().join("state"),
            cache_dir: temp.path().join("cache"),
        };
        assert_eq!(
            super::hosted_listing(&paths, false),
            serde_json::Value::Null
        );
        assert_eq!(
            super::hosted_listing(&paths, true),
            serde_json::json!({ "sandboxes": [] }),
            "a readable, empty state tree is an empty list"
        );
    }

    #[tokio::test]
    async fn prune_guard_matrix_is_fail_closed() {
        let temp = tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-matrix");
        let ttl = chrono::Duration::hours(72);
        let protected = vec!["preprod".to_owned(), "release".to_owned()];

        let valid_provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![branch.branch.clone()],
            observed_at: branch.observed_at,
        });
        let valid = super::select_prune_candidates(
            &super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &valid_provider,
                stamp_runner: &stamp,
                targets: vec![],

                modal: true,
            },
            "acme",
            "prj_demo",
            &protected,
            ttl,
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert!(valid.rows[0].selected);
        assert_eq!(valid.candidates.len(), 1);
        assert_eq!(valid_provider.0.lock().unwrap().delete_calls, 0);

        let mut identity_cases = Vec::new();
        let mut changed = stamp.identity.clone();
        changed.project_id = uuid::Uuid::new_v4();
        identity_cases.push(("project_id", changed));
        let mut changed = stamp.identity.clone();
        changed.environment = "other-environment".to_owned();
        identity_cases.push(("environment", changed));
        let mut changed = stamp.identity.clone();
        changed.provider = "planetscale".to_owned();
        identity_cases.push(("provider", changed));
        let mut changed = stamp.identity.clone();
        changed.organization = "other-org".to_owned();
        identity_cases.push(("organization", changed));
        let mut changed = stamp.identity.clone();
        changed.database_name = "other-project".to_owned();
        identity_cases.push(("database_name", changed));
        let mut changed = stamp.identity.clone();
        changed.branch = "rbx-other".to_owned();
        identity_cases.push(("branch", changed));
        let mut changed = stamp.identity.clone();
        changed.namespace = "rbx-wrong".to_owned();
        identity_cases.push(("namespace", changed));
        let mut changed = stamp.identity.clone();
        changed.source_branch = "other-source".to_owned();
        identity_cases.push(("source_branch", changed));
        let mut changed = stamp.identity.clone();
        changed.project_id = uuid::Uuid::nil();
        identity_cases.push(("nil_project_id", changed));
        let mut changed = stamp.identity.clone();
        changed.environment.clear();
        identity_cases.push(("empty_environment", changed));

        for (fact, identity) in identity_cases {
            let provider = FakeProvider::with_listing(ObservedBranchListing {
                branches: vec![branch.branch.clone()],
                observed_at: branch.observed_at,
            });
            let runner = FakeStampRunner {
                identity,
                inspect_calls: Arc::new(Mutex::new(0)),
                failure: None,
            };
            let selection = super::select_prune_candidates(
                &super::RemoteStackDependencies {
                    project_id: config.project.id,
                    repository: temp.path(),
                    paths: &paths,
                    provider: &provider,
                    stamp_runner: &runner,
                    targets: vec![],

                    modal: true,
                },
                "acme",
                "prj_demo",
                &protected,
                ttl,
                &OperationCancellation::default(),
            )
            .await
            .unwrap();
            assert!(!selection.rows[0].selected, "changed fact {fact}");
            assert!(
                selection.rows[0].reason.starts_with("identity_rejected:"),
                "changed fact {fact} has explicit rejection: {}",
                selection.rows[0].reason
            );
            assert_eq!(provider.0.lock().unwrap().delete_calls, 0);
            assert_eq!(*runner.inspect_calls.lock().unwrap(), 1);
        }

        for code in ["identity_stamp_duplicate", "identity_stamp_malformed"] {
            let provider = FakeProvider::with_listing(ObservedBranchListing {
                branches: vec![branch.branch.clone()],
                observed_at: branch.observed_at,
            });
            let runner = FakeStampRunner {
                identity: stamp.identity.clone(),
                inspect_calls: Arc::new(Mutex::new(0)),
                failure: Some(code),
            };
            let selection = super::select_prune_candidates(
                &super::RemoteStackDependencies {
                    project_id: config.project.id,
                    repository: temp.path(),
                    paths: &paths,
                    provider: &provider,
                    stamp_runner: &runner,
                    targets: vec![],

                    modal: true,
                },
                "acme",
                "prj_demo",
                &protected,
                ttl,
                &OperationCancellation::default(),
            )
            .await
            .unwrap();
            assert_eq!(
                selection.rows[0].reason,
                format!("identity_rejected:{code}")
            );
            assert_eq!(provider.0.lock().unwrap().delete_calls, 0);
        }

        for name in ["other", "RBX-lookalike", "rbx", "preprod", "MAIN", "prod"] {
            let rejected = observed_branch(name, branch.branch.created_at);
            let provider = FakeProvider::with_listing(ObservedBranchListing {
                branches: vec![rejected.branch],
                observed_at: rejected.observed_at,
            });
            let selection = super::select_prune_candidates(
                &super::RemoteStackDependencies {
                    project_id: config.project.id,
                    repository: temp.path(),
                    paths: &paths,
                    provider: &provider,
                    stamp_runner: &stamp,
                    targets: vec![],

                    modal: true,
                },
                "acme",
                "prj_demo",
                &protected,
                ttl,
                &OperationCancellation::default(),
            )
            .await
            .unwrap();
            assert!(!selection.rows[0].selected, "name guard {name}");
            assert_eq!(provider.0.lock().unwrap().delete_calls, 0);
        }

        let (base_config, base_paths, base_branch, base_stamp) =
            remote_fixture(temp.path(), "release");
        let base_provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![base_branch.branch],
            observed_at: base_branch.observed_at,
        });
        let base_selection = super::select_prune_candidates(
            &super::RemoteStackDependencies {
                project_id: base_config.project.id,
                repository: temp.path(),
                paths: &base_paths,
                provider: &base_provider,
                stamp_runner: &base_stamp,
                targets: vec![],

                modal: true,
            },
            "acme",
            "prj_demo",
            &protected,
            ttl,
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert!(
            !base_selection.rows[0].selected,
            "configured source base is protected"
        );
        assert_eq!(base_provider.0.lock().unwrap().delete_calls, 0);
    }

    #[tokio::test]
    async fn prune_requires_verified_identity_stamp() {
        let temp = tempdir().unwrap();
        let (config, paths, branch, mut stamp) = remote_fixture(temp.path(), "feature-safe");
        stamp.identity.project_id = uuid::Uuid::new_v4();
        let listing = ObservedBranchListing {
            branches: vec![branch.branch.clone()],
            observed_at: branch.observed_at,
        };
        let provider = FakeProvider::with_listing(listing);
        let result = super::dispatch_remote(
            &prune_cli(false),
            &Output::new(false, ColorChoice::Never),
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            &OperationCancellation::default(),
            super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &provider,
                stamp_runner: &stamp,
                targets: super::remote_xata_targets(&config).unwrap(),

                modal: true,
            },
        )
        .await;
        assert!(
            result.is_ok(),
            "mismatched stamps are rejected, not deleted"
        );
        let state = provider.0.lock().unwrap();
        assert_eq!(state.direct_url_calls, 1);
        assert_eq!(state.delete_calls, 0);
        assert_eq!(*stamp.inspect_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn prune_dry_run_fixture_reads_metadata_but_never_deletes() {
        let temp = tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-dry");
        let provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![branch.branch.clone()],
            observed_at: branch.observed_at,
        });
        super::dispatch_remote(
            &prune_cli(true),
            &Output::new(false, ColorChoice::Never),
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            &OperationCancellation::default(),
            super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &provider,
                stamp_runner: &stamp,
                targets: super::remote_xata_targets(&config).unwrap(),

                modal: true,
            },
        )
        .await
        .unwrap();
        let state = provider.0.lock().unwrap();
        assert_eq!(state.list_calls, 1);
        assert_eq!(state.direct_url_calls, 1);
        assert_eq!(state.delete_calls, 0);
        assert_eq!(*stamp.inspect_calls.lock().unwrap(), 1);
        assert!(!paths.jobs(config.project.id).exists());
    }

    #[tokio::test]
    async fn prune_prevalidates_entire_listing_before_identity_or_delete() {
        let temp = tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-invalid");
        let mut future = branch.branch.clone();
        future.id = "future-id".to_owned();
        future.name = "rbx-future".to_owned();
        future.created_at = branch.observed_at + chrono::Duration::seconds(1);
        let provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![branch.branch, future],
            observed_at: branch.observed_at,
        });
        let error = super::dispatch_remote(
            &prune_cli(false),
            &Output::new(false, ColorChoice::Never),
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            &OperationCancellation::default(),
            super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &provider,
                stamp_runner: &stamp,
                targets: super::remote_xata_targets(&config).unwrap(),

                modal: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "provider_branch_listing_unavailable");
        let state = provider.0.lock().unwrap();
        assert_eq!(state.direct_url_calls, 0);
        assert_eq!(state.delete_calls, 0);
        assert_eq!(*stamp.inspect_calls.lock().unwrap(), 0);
    }

    /// A cancellation is the operator's answer, never a fact about the repo.
    mod r2_key_interruption {
        use repobox_core::{ErrorKind, RepoboxError};

        use crate::environment::interruption_error;

        /// The bug this guards: the vault read's catch-all absorbed every
        /// error, so a Ctrl-C during `stack up --data clone` left the six
        /// names unresolved and surfaced as `hosted_data_dump_unsupported` —
        /// telling a human, and any automation reading the code, that their R2
        /// credentials were missing when all they did was stop the command.
        #[test]
        fn only_an_interruption_is_re_raised_rather_than_reported() {
            for code in [
                "operation_interrupted",
                "operation_interrupted_cleanup_incomplete",
            ] {
                assert!(
                    interruption_error(&RepoboxError::new(ErrorKind::Runtime, code, "stopped")),
                    "{code} must be re-raised"
                );
            }
            // A vault that genuinely could not be read is one reason among
            // several why a name might be unresolvable, so it is reported in
            // the refusal rather than replacing it.
            for code in ["secret_bundle_failed", "hosted_secret_source_unsupported"] {
                assert!(
                    !interruption_error(&RepoboxError::new(ErrorKind::Runtime, code, "broken")),
                    "{code} must be reported, not raised"
                );
            }
        }
    }

    /// `--public` is create-time, so a launch that will resume cannot honour it.
    mod daytona_public_posture {
        use repobox_core::paths::RepoboxPaths;
        use repobox_runtime_daytona::DaytonaRuntime;
        use tempfile::tempdir;

        use super::super::refuse_public_over_existing_private_sandbox;

        /// Seed one Daytona launch record with a chosen posture and delete state.
        fn seed_daytona_record(
            paths: &RepoboxPaths,
            environment: &str,
            public: bool,
            delete_requested: bool,
        ) {
            let workspace_id = uuid::Uuid::nil();
            let launch_id = "posture";
            let mut record = repobox_runtime_modal::HostedRecord::reservation_for(
                repobox_runtime_daytona::PROVIDER,
                "sb-posture",
                workspace_id,
                environment,
            );
            record.sandbox_id = Some("sb-posture".to_owned());
            record.public = public;
            record.delete_requested = delete_requested;
            let path = repobox_runtime_hosted::record::record_path(
                paths,
                repobox_runtime_daytona::PROVIDER,
                workspace_id,
                environment,
                launch_id,
            );
            repobox_runtime_modal::write_hosted_record(&path, &record)
                .expect("seed daytona record");
        }

        fn posture_runtime(paths: &RepoboxPaths, environment: &str) -> DaytonaRuntime {
            DaytonaRuntime::for_workspace(
                paths.state_dir.join("checkout"),
                uuid::Uuid::nil(),
                environment,
                paths.clone(),
            )
        }

        /// `--public` cannot be applied to a sandbox that already exists, so it is
        /// refused rather than ignored — but the refusal must not outlive the
        /// sandbox it is about.
        ///
        /// The delete case is the one worth pinning. This refusal's own suggestion
        /// is "`stack down --delete` and launch again with `--public`", and
        /// `--delete` sets `delete_requested` while KEEPING the record until a
        /// later pass observes the sandbox gone. A guard that asked
        /// `latest_record` would therefore refuse the operator's next command —
        /// the remedy failing when followed, which is the worst shape a refusal
        /// can have. It asks the launch's own `resumable_launch_record` instead.
        #[test]
        fn public_is_refused_only_while_a_private_sandbox_is_still_resumable() {
            let temp = tempdir().unwrap();
            let paths = RepoboxPaths {
                config_dir: temp.path().join("config"),
                state_dir: temp.path().join("state"),
                cache_dir: temp.path().join("cache"),
            };

            // Nothing recorded: the launch will create, so the flag applies.
            let runtime = posture_runtime(&paths, "posture-empty");
            refuse_public_over_existing_private_sandbox(&runtime, true).expect("a first launch");

            // A live private sandbox: refused, and the message names it.
            seed_daytona_record(&paths, "posture-private", false, false);
            let runtime = posture_runtime(&paths, "posture-private");
            let error =
                refuse_public_over_existing_private_sandbox(&runtime, true).expect_err("private");
            assert_eq!(error.code, "hosted_operation_unsupported");
            assert!(error.message.contains("sb-posture"), "{}", error.message);
            // Without the flag there is nothing to refuse.
            refuse_public_over_existing_private_sandbox(&runtime, false).expect("no flag");

            // Already public: the flag and the sandbox agree.
            seed_daytona_record(&paths, "posture-public", true, false);
            let runtime = posture_runtime(&paths, "posture-public");
            refuse_public_over_existing_private_sandbox(&runtime, true).expect("already public");

            // Deletion accepted for a private sandbox: the next launch creates a
            // fresh one, so `--public` is exactly what the operator was told to do.
            seed_daytona_record(&paths, "posture-deleting", false, true);
            let runtime = posture_runtime(&paths, "posture-deleting");
            refuse_public_over_existing_private_sandbox(&runtime, true)
                .expect("a record whose delete was accepted is not resumable, so the flag applies");
        }
    }

    /// Seed one hosted launch record for the machine-wide reap to find.
    fn seed_hosted_record(
        paths: &RepoboxPaths,
        launch_id: &str,
        expires_in: chrono::Duration,
    ) -> std::path::PathBuf {
        let workspace_id = uuid::Uuid::nil();
        let mut record = repobox_runtime_modal::HostedRecord::reservation_for(
            repobox_runtime_modal::PROVIDER,
            format!("rbx-{launch_id}"),
            workspace_id,
            "feature/hosted-union",
        );
        record.sandbox_id = Some(format!("sb-{launch_id}"));
        record.expires_at = chrono::Utc::now() + expires_in;
        let path = repobox_runtime_modal::record_path(
            paths,
            workspace_id,
            "feature/hosted-union",
            launch_id,
        );
        repobox_runtime_modal::write_hosted_record(&path, &record).expect("seed hosted record");
        path
    }

    /// The hosted union is additive: the Xata half makes exactly the same calls
    /// it made before the reap existed, and a hosted launch inside its own TTL
    /// is not collateral damage of a Xata prune.
    #[tokio::test]
    async fn the_hosted_union_leaves_the_xata_half_unchanged() {
        let temp = tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-union");
        let hosted = seed_hosted_record(&paths, "live", chrono::Duration::hours(5));
        let provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![branch.branch.clone()],
            observed_at: branch.observed_at,
        });
        super::dispatch_remote(
            &prune_cli(false),
            &Output::new(false, ColorChoice::Never),
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            &OperationCancellation::default(),
            super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &provider,
                stamp_runner: &stamp,
                targets: super::remote_xata_targets(&config).unwrap(),

                modal: true,
            },
        )
        .await
        .unwrap();

        let state = provider.0.lock().unwrap();
        // Byte-for-byte the expectations of
        // `prune_drives_verified_delete_and_persists_terminal_job`.
        assert_eq!(state.list_calls, 1);
        assert_eq!(state.get_calls, 2, "selection is re-read before deletion");
        assert_eq!(state.direct_url_calls, 3);
        assert_eq!(state.delete_calls, 1);
        assert_eq!(state.events.last(), Some(&"delete"));
        assert!(
            hosted.exists(),
            "a hosted launch inside its TTL must survive a Xata prune"
        );
    }

    /// The driver's dry-run half at the `stack` layer: it plans, it reports,
    /// and it reaches no mutation — including the sidecar, which is why this
    /// test can run without one.
    #[tokio::test]
    async fn the_hosted_reap_driver_plans_without_reaping_on_a_dry_run() {
        let temp = tempdir().unwrap();
        let (_, paths, _, _) = remote_fixture(temp.path(), "feature-dry-hosted");
        let expired = seed_hosted_record(&paths, "expired", -chrono::Duration::hours(1));

        let report = super::drive_hosted_reap(
            &prune_cli(true),
            &Output::new(false, ColorChoice::Never),
            &paths,
            chrono::Duration::hours(72),
            &OperationCancellation::default(),
        )
        .await
        .expect("dry-run reap");

        assert_eq!(report.planned_rows().len(), 1);
        assert!(report.reaped.is_none(), "a dry run performs no reap");
        assert!(report.orphaned_secret_bundles.is_none());
        assert!(expired.exists(), "a dry run deletes no record");
    }

    #[tokio::test]
    async fn prune_drives_verified_delete_and_persists_terminal_job() {
        let temp = tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-delete");
        let provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![branch.branch.clone()],
            observed_at: branch.observed_at,
        });
        super::dispatch_remote(
            &prune_cli(false),
            &Output::new(false, ColorChoice::Never),
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            &OperationCancellation::default(),
            super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &provider,
                stamp_runner: &stamp,
                targets: super::remote_xata_targets(&config).unwrap(),

                modal: true,
            },
        )
        .await
        .unwrap();
        let state = provider.0.lock().unwrap();
        assert_eq!(state.list_calls, 1);
        assert_eq!(state.get_calls, 2, "selection is re-read before deletion");
        assert_eq!(
            state.direct_url_calls, 3,
            "identity is checked at every safety boundary"
        );
        assert_eq!(state.delete_calls, 1);
        assert_eq!(state.events.last(), Some(&"delete"));
        drop(state);

        let store = repobox_core::jobs::JobStore::new(paths.jobs(config.project.id));
        let jobs = store.list().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, repobox_core::jobs::JobStatus::Succeeded);
        assert_eq!(
            super::checkpoint(&jobs[0].steps[0]).unwrap().phase,
            super::PrunePhase::Deleted
        );
    }

    async fn prune_resume_counts_only_current_mutations_and_unblocks_selected_absence() {
        let temp = tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-resume");
        let protected = observed_branch("preprod", branch.branch.created_at);
        let provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![protected.branch],
            observed_at: branch.observed_at,
        });
        provider
            .0
            .lock()
            .unwrap()
            .current
            .insert(branch.branch.id.clone(), branch.clone());
        let store = repobox_core::jobs::JobStore::new(paths.jobs(config.project.id));
        let scope = super::prune_scope("acme", "prj_demo");
        let target = super::remote_xata_targets(&config).unwrap().remove(0);
        let dependencies = super::RemoteStackDependencies {
            project_id: config.project.id,
            repository: temp.path(),
            paths: &paths,
            provider: &provider,
            stamp_runner: &stamp,
            targets: vec![target.clone()],

            modal: true,
        };

        let mut deleting = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            config.project.id,
            &scope,
            [branch.branch.id.clone()],
        );
        deleting.status = repobox_core::jobs::JobStatus::Failed;
        deleting.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&branch, super::PrunePhase::Deleting)).unwrap();
        store.append_fsynced(&deleting).unwrap();
        let progress = super::resume_prune_job(
            &Output::new(false, ColorChoice::Never),
            &dependencies,
            &target,
            chrono::Duration::hours(72),
            &store,
            deleting,
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            progress.deleted, 1,
            "a resumed delete performed now is reported"
        );
        assert_eq!(progress.reconciled_absent, 0);

        {
            let mut state = provider.0.lock().unwrap();
            state
                .current
                .insert(branch.branch.id.clone(), branch.clone());
            state.delete_returns_not_found = true;
        }
        let mut ambiguous_delete = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            config.project.id,
            &scope,
            [branch.branch.id.clone()],
        );
        ambiguous_delete.status = repobox_core::jobs::JobStatus::Failed;
        ambiguous_delete.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&branch, super::PrunePhase::Deleting)).unwrap();
        store.append_fsynced(&ambiguous_delete).unwrap();
        let progress = super::resume_prune_job(
            &Output::new(false, ColorChoice::Never),
            &dependencies,
            &target,
            chrono::Duration::hours(72),
            &store,
            ambiguous_delete.clone(),
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        provider.0.lock().unwrap().delete_returns_not_found = false;
        assert_eq!(progress.deleted, 0);
        assert_eq!(progress.reconciled_absent, 1);
        assert_eq!(
            super::checkpoint(&store.get(ambiguous_delete.id).unwrap().steps[0])
                .unwrap()
                .reason,
            "reconciled_delete_not_found_confirmed_absent"
        );

        let mut deleting_after_provider_success = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            config.project.id,
            &scope,
            [branch.branch.id.clone()],
        );
        deleting_after_provider_success.status = repobox_core::jobs::JobStatus::Failed;
        deleting_after_provider_success.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&branch, super::PrunePhase::Deleting)).unwrap();
        store
            .append_fsynced(&deleting_after_provider_success)
            .unwrap();
        let delete_calls = provider.0.lock().unwrap().delete_calls;
        let progress = super::resume_prune_job(
            &Output::new(false, ColorChoice::Never),
            &dependencies,
            &target,
            chrono::Duration::hours(72),
            &store,
            deleting_after_provider_success,
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(progress.deleted, 0);
        assert_eq!(progress.reconciled_absent, 1);
        assert_eq!(provider.0.lock().unwrap().delete_calls, delete_calls);

        let absent = observed_branch(
            &stamp.identity.branch,
            chrono::Utc::now() - chrono::Duration::hours(100),
        );
        let mut selected = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            config.project.id,
            &scope,
            [absent.branch.id.clone()],
        );
        selected.status = repobox_core::jobs::JobStatus::Failed;
        selected.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&absent, super::PrunePhase::Selected)).unwrap();
        store.append_fsynced(&selected).unwrap();
        let progress = super::resume_prune_job(
            &Output::new(false, ColorChoice::Never),
            &dependencies,
            &target,
            chrono::Duration::hours(72),
            &store,
            selected.clone(),
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            progress.deleted, 0,
            "absence is not claimed as a new delete"
        );
        assert_eq!(progress.reconciled_absent, 1);
        let reconciled = store.get(selected.id).unwrap();
        assert_eq!(reconciled.status, repobox_core::jobs::JobStatus::Succeeded);
        assert_eq!(
            reconciled.steps[0].status,
            repobox_core::jobs::StepStatus::Skipped
        );
        assert_eq!(
            super::checkpoint(&reconciled.steps[0]).unwrap().phase,
            super::PrunePhase::Deleted
        );
        assert_eq!(
            provider.0.lock().unwrap().delete_calls,
            2,
            "one successful delete and one confirmed not-found response were attempted"
        );

        let mut already_deleted = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            config.project.id,
            &scope,
            [branch.branch.id.clone()],
        );
        already_deleted.status = repobox_core::jobs::JobStatus::Failed;
        already_deleted.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&branch, super::PrunePhase::Deleted)).unwrap();
        store.append_fsynced(&already_deleted).unwrap();
        let provider_events = provider.0.lock().unwrap().events.len();
        let progress = super::resume_prune_job(
            &Output::new(false, ColorChoice::Never),
            &dependencies,
            &target,
            chrono::Duration::hours(72),
            &store,
            already_deleted,
            &OperationCancellation::default(),
        )
        .await
        .unwrap();
        assert_eq!(progress, super::PruneProgress::default());
        assert_eq!(provider.0.lock().unwrap().events.len(), provider_events);

        super::dispatch_remote(
            &prune_cli(false),
            &Output::new(false, ColorChoice::Never),
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            &OperationCancellation::default(),
            dependencies,
        )
        .await
        .unwrap();
        assert_eq!(
            provider.0.lock().unwrap().list_calls,
            1,
            "fresh listing follows resume"
        );
    }

    #[test]
    fn provider_branch_listing_unavailable_is_non_mutating() {
        let error = super::provider_listing_unavailable(RepoboxError::new(
            ErrorKind::Runtime,
            "xata_branch_listing_unavailable",
            "missing provider timestamp",
        ));
        assert_eq!(error.code, "provider_branch_listing_unavailable");
        assert_eq!(error.exit_code(), 1);
    }

    #[test]
    fn prune_age_uses_provider_time_and_is_strict_fail_closed() {
        let created_at = chrono::DateTime::parse_from_rfc3339("2026-08-10T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let ttl = chrono::Duration::hours(72);
        let mut observed = observed_branch("rbx-age", created_at);
        observed.observed_at = created_at + ttl;
        assert_eq!(
            super::observed_age(&observed, Some(ttl)).unwrap(),
            (259_200, false)
        );
        observed.observed_at += chrono::Duration::seconds(1);
        assert_eq!(
            super::observed_age(&observed, Some(ttl)).unwrap(),
            (259_201, true)
        );
        observed.observed_at = created_at - chrono::Duration::seconds(1);
        assert_eq!(
            super::observed_age(&observed, Some(ttl)).unwrap_err().code,
            "provider_branch_listing_unavailable"
        );
        assert!(super::parse_prune_ttl(Some("9223372036854775807h")).is_err());
    }

    #[tokio::test]
    async fn prune_revalidates_target_immediately_before_delete() {
        let created_at = chrono::Utc::now() - chrono::Duration::hours(100);
        let current = observed_branch("rbx-revalidate", created_at);
        let saved = prune_checkpoint(&current, super::PrunePhase::Deleting);
        super::revalidate_observed_target(&saved, &current, chrono::Duration::hours(72)).unwrap();

        let mut changed_id = current.clone();
        changed_id.branch.id = "replacement-id".to_owned();
        assert!(
            super::revalidate_observed_target(&saved, &changed_id, chrono::Duration::hours(72))
                .is_err()
        );
        let mut changed_name = current.clone();
        changed_name.branch.name = "rbx-replaced".to_owned();
        assert!(
            super::revalidate_observed_target(&saved, &changed_name, chrono::Duration::hours(72))
                .is_err()
        );
        let mut non_monotonic = current.clone();
        non_monotonic.observed_at = saved.observed_at - chrono::Duration::seconds(1);
        assert!(
            super::revalidate_observed_target(&saved, &non_monotonic, chrono::Duration::hours(72))
                .is_err()
        );

        let temp = tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-toctou");
        let provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![branch.branch.clone()],
            observed_at: branch.observed_at,
        });
        provider
            .0
            .lock()
            .unwrap()
            .current
            .get_mut(&branch.branch.id)
            .unwrap()
            .branch
            .name = "rbx-reused-id".to_owned();
        let store = repobox_core::jobs::JobStore::new(paths.jobs(config.project.id));
        let mut job = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            config.project.id,
            super::prune_scope("acme", "prj_demo"),
            [branch.branch.id.clone()],
        );
        job.status = repobox_core::jobs::JobStatus::Failed;
        job.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&branch, super::PrunePhase::Selected)).unwrap();
        store.append_fsynced(&job).unwrap();
        let target = super::remote_xata_targets(&config).unwrap().remove(0);
        let error = super::resume_prune_job(
            &Output::new(false, ColorChoice::Never),
            &super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &provider,
                stamp_runner: &stamp,
                targets: vec![target.clone()],

                modal: true,
            },
            &target,
            chrono::Duration::hours(72),
            &store,
            job,
            &OperationCancellation::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "provider_branch_listing_unavailable");
        assert_eq!(provider.0.lock().unwrap().delete_calls, 0);
    }

    #[tokio::test]
    async fn prune_checkpoint_state_machine_is_fsynced_and_crash_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let store = repobox_core::jobs::JobStore::new(temp.path().join("jobs.jsonl"));
        let project_id = uuid::Uuid::new_v4();
        let scope = super::prune_scope("acme", "prj");
        let branch = observed_branch(
            "rbx-checkpoint",
            chrono::Utc::now() - chrono::Duration::hours(100),
        );
        let mut job = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            project_id,
            &scope,
            [branch.branch.id.clone()],
        );
        let mut checkpoint = prune_checkpoint(&branch, super::PrunePhase::Selected);
        job.steps[0].resource = serde_json::to_value(&checkpoint).unwrap();
        store.append_fsynced(&job).unwrap();
        assert_eq!(
            super::resumable_prune_job(&store, project_id, &scope)
                .unwrap()
                .unwrap()
                .id,
            job.id
        );

        checkpoint.phase = super::PrunePhase::Deleting;
        super::update_checkpoint(&store, &mut job, 0, &checkpoint).unwrap();
        let resumed = super::resumable_prune_job(&store, project_id, &scope)
            .unwrap()
            .unwrap();
        assert_eq!(
            super::checkpoint(&resumed.steps[0]).unwrap().phase,
            super::PrunePhase::Deleting
        );

        checkpoint.phase = super::PrunePhase::Deleted;
        super::update_checkpoint(&store, &mut job, 0, &checkpoint).unwrap();
        let terminalizable = super::resumable_prune_job(&store, project_id, &scope)
            .unwrap()
            .unwrap();
        assert_eq!(terminalizable.id, job.id);
        job.status = repobox_core::jobs::JobStatus::Succeeded;
        job.sequence += 1;
        store.append_fsynced(&job).unwrap();
        assert!(
            super::resumable_prune_job(&store, project_id, &scope)
                .unwrap()
                .is_none()
        );

        let canceled_scope = super::prune_scope("acme", "canceled");
        let mut canceled = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            project_id,
            &canceled_scope,
            [branch.branch.id.clone()],
        );
        canceled.status = repobox_core::jobs::JobStatus::Canceled;
        canceled.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&branch, super::PrunePhase::Selected)).unwrap();
        store.append_fsynced(&canceled).unwrap();
        assert!(
            super::resumable_prune_job(&store, project_id, &canceled_scope)
                .unwrap()
                .is_none(),
            "explicit cancellation is terminal and never authorizes later deletion"
        );

        canceled.status = repobox_core::jobs::JobStatus::Failed;
        canceled.environment = super::prune_scope("acme", "failed");
        store.append_fsynced(&canceled).unwrap();
        assert_eq!(
            super::resumable_prune_job(&store, project_id, &canceled.environment)
                .unwrap()
                .unwrap()
                .id,
            canceled.id,
            "failed/crashed work remains explicitly resumable"
        );

        prune_resume_counts_only_current_mutations_and_unblocks_selected_absence().await;
    }

    #[tokio::test]
    async fn prune_cancellation_is_between_durable_targets() {
        let temp = tempfile::tempdir().unwrap();
        let (config, paths, branch, stamp) = remote_fixture(temp.path(), "feature-cancel");
        let provider = FakeProvider::with_listing(ObservedBranchListing {
            branches: vec![branch.branch.clone()],
            observed_at: branch.observed_at,
        });
        let cancellation = OperationCancellation::default();
        provider.0.lock().unwrap().cancel_on_delete = Some(cancellation.clone());
        let store = repobox_core::jobs::JobStore::new(paths.jobs(config.project.id));
        let mut job = repobox_core::jobs::JobRecord::new(
            repobox_core::jobs::JobKind::EnvironmentPrune,
            config.project.id,
            super::prune_scope("acme", "prj_demo"),
            [branch.branch.id.clone(), "later-id".to_owned()],
        );
        job.status = repobox_core::jobs::JobStatus::Failed;
        job.steps[0].resource =
            serde_json::to_value(prune_checkpoint(&branch, super::PrunePhase::Deleting)).unwrap();
        let mut later = branch.clone();
        later.branch.id = "later-id".to_owned();
        job.steps[1].resource =
            serde_json::to_value(prune_checkpoint(&later, super::PrunePhase::Selected)).unwrap();
        store.append_fsynced(&job).unwrap();
        let target = super::remote_xata_targets(&config).unwrap().remove(0);
        let error = super::resume_prune_job(
            &Output::new(false, ColorChoice::Never),
            &super::RemoteStackDependencies {
                project_id: config.project.id,
                repository: temp.path(),
                paths: &paths,
                provider: &provider,
                stamp_runner: &stamp,
                targets: vec![target.clone()],

                modal: true,
            },
            &target,
            chrono::Duration::hours(72),
            &store,
            job.clone(),
            &cancellation,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "operation_interrupted");
        let persisted = store.get(job.id).unwrap();
        assert_eq!(persisted.status, repobox_core::jobs::JobStatus::Canceled);
        assert_eq!(
            super::checkpoint(&persisted.steps[0]).unwrap().phase,
            super::PrunePhase::Deleted
        );
        assert_eq!(
            super::checkpoint(&persisted.steps[1]).unwrap().phase,
            super::PrunePhase::Selected
        );
        assert_eq!(provider.0.lock().unwrap().delete_calls, 1);
        assert!(
            super::resumable_prune_job(&store, config.project.id, &job.environment)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn offline_environment_preserves_detached_short_commit_fallback() {
        let repository = tempdir().expect("detached repository");
        fs::create_dir(repository.path().join(".git")).unwrap();
        fs::write(
            repository.path().join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();

        assert_eq!(
            super::offline_current_environment(repository.path()).unwrap(),
            "detached-0123456789ab"
        );
    }

    #[test]
    fn offline_environment_resolves_linked_worktree_gitdir() {
        let repository = tempdir().expect("repository");
        let linked = repository.path().join("linked/member");
        let git_directory = repository.path().join("main.git/worktrees/linked");
        fs::create_dir_all(&linked).unwrap();
        fs::create_dir_all(&git_directory).unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", git_directory.display()),
        )
        .unwrap();
        fs::write(
            git_directory.join("HEAD"),
            "ref: refs/heads/feature/linked-worktree\n",
        )
        .unwrap();

        assert_eq!(
            super::offline_current_environment(&linked).unwrap(),
            "feature/linked-worktree"
        );
    }

    #[test]
    fn pre_launch_defense_rejects_wrapper_control_without_echoing_it() {
        let sentinel = "wrapper-control-sentinel";
        let variables = BTreeMap::from([(
            crate::secrets::INFISICAL_WRAPPER_PASSPHRASE.to_owned(),
            sentinel.to_owned(),
        )]);
        let error = super::reject_wrapper_control_before_launch(&variables).unwrap_err();
        assert_eq!(error.code, "secret_bundle_failed");
        assert!(!error.message.contains(sentinel));
        assert!(
            !error
                .message
                .contains(crate::secrets::INFISICAL_WRAPPER_PASSPHRASE)
        );
    }

    use super::{
        AttachmentConfig, BaseBundleRef, BindingObservation, BindingTable, BuildArgAudit,
        GuardOutcome, GuardSeverity, LAYER_ATTACHMENT, ModeSelections, ResolutionActivityCounters,
        ResolvedBinding, SERVICE_CONFIG_ENV, SERVICE_CONFIG_OUTPUT_FILE,
        SERVICE_CONFIG_SOURCE_FILE, StackEnvironment, StateReachability, WorkspaceContext,
        affirmative_response, compare_image_build_args, environment_for_member,
        environment_mode_selections, expand_templates, explicit_mode_selections,
        generate_service_config, image_binding_services, image_inspect_is_raw_manifest,
        merge_side_bundles, parse_image_build_args, pin_image_bindings, plan_service_config,
        planned_stack_environment, prepare_service_config, reject_shared_migration,
        resolve_image_build_arg_values, resolve_modes, resolve_modes_with_activity_counters,
        resolve_modes_with_hosted_runtime, resolve_stack_environment,
        resolved_environment_assignments, stack_plan, stack_status_from_table, take_hosted_runtime,
        validate_explicit_mode_flags, validate_write_escalation_mode,
    };
    use crate::cli::{EnvironmentSelector, ShareMode, StackUpArgs};
    use repobox_core::runtime_selector::RuntimeSelector;
    use repobox_core::workspace::WorkspaceRuntimeConfig;

    const WORKSPACE_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/neura-workspace/repobox.workspace.yml"
    ));

    /// These tests exercise argv arithmetic, not reporting; the alias's
    /// deprecation notice is pinned end-to-end in `tests/cli.rs` instead.
    fn quiet_output() -> Output {
        Output::new(false, crate::cli::ColorChoice::Never)
    }

    fn args() -> StackUpArgs {
        StackUpArgs {
            environment: EnvironmentSelector::default(),
            local: Vec::new(),
            shared: Vec::new(),
            branch: Vec::new(),
            runtime: None,
            hosted: Vec::new(),
            off: Vec::new(),
            image: Vec::new(),
            write: false,
            detach: false,
            no_tui: false,
            frontend_root: None,
            harness_root: None,
            data: None,
            scenario: None,
            public: false,
            no_desktop: false,
            snapshot: None,
            share: None,
        }
    }

    fn workspace() -> WorkspaceContext {
        let directory = tempdir().expect("workspace tempdir");
        let manifest = directory.path().join("repobox.workspace.yml");
        fs::write(&manifest, WORKSPACE_FIXTURE).expect("write workspace fixture");
        let nested = directory.path().join("services/api");
        fs::create_dir_all(&nested).expect("create nested workspace directory");
        let context = WorkspaceContext::load(&nested).expect("load workspace context");

        assert_eq!(context.workspace_root, directory.path());
        assert_eq!(context.manifest_path, manifest);
        assert_eq!(context.config.workspace.name, "platform");
        assert!(!context.paths.state_dir.as_os_str().is_empty());
        context
    }

    fn workspace_config() -> WorkspaceConfig {
        WorkspaceConfig::from_yaml(WORKSPACE_FIXTURE).expect("parse workspace fixture")
    }

    #[test]
    fn local_roots_traverse_declared_edges_and_stop_at_non_local_nodes() {
        let mut config = workspace_config();
        config
            .bindings
            .get_mut("api")
            .expect("api fixture")
            .consumes = vec![
            "postgres".to_owned(),
            "redis".to_owned(),
            "blob".to_owned(),
            "temporal".to_owned(),
        ];
        config
            .state
            .get_mut("postgres")
            .expect("postgres fixture")
            .consumes = vec!["nats".to_owned()];
        let mut selections = ModeSelections::default();
        selections
            .flags
            .insert("api".to_owned(), BindingMode::Local);

        let table = resolve_modes(&config, "feature/reachable", &selections, false)
            .expect("resolve explicit topology");

        assert_eq!(
            table.reachability.nodes,
            BTreeSet::from([
                "api".to_owned(),
                "blob".to_owned(),
                "postgres".to_owned(),
                "redis".to_owned(),
                "temporal".to_owned(),
            ])
        );
        assert!(table.reachability.contains_local_state("redis"));
        assert!(!table.reachability.contains("nats"));
    }

    #[test]
    fn reachable_local_state_requires_complete_container_recipe_before_downstream_activity() {
        let mut config = workspace_config();
        config
            .bindings
            .get_mut("api")
            .expect("api fixture")
            .consumes = vec!["redis".to_owned()];
        config.state.get_mut("redis").expect("redis fixture").local = Some(StateLocalConfig {
            image: Some(String::new()),
            host_port: None,
            container_port: None,
            command: Vec::new(),
            environment: BTreeMap::new(),
            healthcheck: None,
        });
        let mut selections = ModeSelections::default();
        selections
            .flags
            .insert("api".to_owned(), BindingMode::Local);
        let mut activity = ResolutionActivityCounters::default();

        let result = resolve_modes_with_activity_counters(
            &config,
            "feature/incomplete",
            &selections,
            false,
            &mut activity,
        );

        let error = result.expect_err("incomplete reachable recipe must fail");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "workspace_manifest_invalid");
        assert!(
            error
                .message
                .contains("reachable local state binding `redis`")
        );
        assert_eq!(activity.guards, 0);
        assert_eq!(activity.secrets, 0);
        assert_eq!(activity.runtime, 0);
    }

    #[test]
    fn topology_rejects_unknown_targets_and_cycles_before_downstream_activity() {
        let mut unknown = workspace_config();
        unknown
            .bindings
            .get_mut("api")
            .expect("api fixture")
            .consumes = vec!["missing".to_owned()];
        let mut selections = ModeSelections::default();
        selections
            .flags
            .insert("api".to_owned(), BindingMode::Local);
        let mut unknown_activity = ResolutionActivityCounters::default();
        let unknown_error = resolve_modes_with_activity_counters(
            &unknown,
            "feature/unknown",
            &selections,
            false,
            &mut unknown_activity,
        )
        .expect_err("unknown target must fail");
        assert_eq!(unknown_error.code, "workspace_manifest_invalid");
        assert_eq!(unknown_activity.guards, 0);
        assert_eq!(unknown_activity.secrets, 0);
        assert_eq!(unknown_activity.runtime, 0);

        let mut cycle = workspace_config();
        cycle.bindings.get_mut("api").expect("api fixture").consumes = vec!["web".to_owned()];
        let mut cycle_activity = ResolutionActivityCounters::default();
        let cycle_error = resolve_modes_with_activity_counters(
            &cycle,
            "feature/cycle",
            &selections,
            false,
            &mut cycle_activity,
        )
        .expect_err("cycle must fail");
        assert_eq!(cycle_error.code, "binding_cycle_detected");
        assert_eq!(cycle_activity.guards, 0);
        assert_eq!(cycle_activity.secrets, 0);
        assert_eq!(cycle_activity.runtime, 0);
    }

    #[test]
    fn unreachable_incomplete_local_state_is_parseable_and_ignored() {
        let mut config = workspace_config();
        let nats = config.state.get_mut("nats").expect("nats fixture");
        nats.default_mode = WorkspaceBindingMode::Local;
        nats.local = Some(StateLocalConfig {
            image: None,
            host_port: None,
            container_port: None,
            command: Vec::new(),
            environment: BTreeMap::new(),
            healthcheck: None,
        });
        let reparsed = WorkspaceConfig::from_yaml(
            &config.to_yaml().expect("serialize incomplete state recipe"),
        )
        .expect("incomplete unreachable state recipe remains parseable");

        let table = resolve_modes(
            &reparsed,
            "feature/unreachable",
            &ModeSelections::default(),
            false,
        )
        .expect("unreachable incomplete recipe is ignored");
        assert!(!table.reachability.contains("nats"));
    }

    #[test]
    fn guards_apply_only_to_reachable_nodes() {
        let mut config = workspace_config();
        config
            .bindings
            .get_mut("worker")
            .expect("worker fixture")
            .consumes = vec!["temporal".to_owned()];
        config
            .state
            .get_mut("postgres")
            .expect("postgres fixture")
            .default_mode = WorkspaceBindingMode::Shared;

        let mut selections = ModeSelections::default();
        selections
            .flags
            .insert("worker".to_owned(), BindingMode::Local);
        let table = resolve_modes(&config, "feature/guards", &selections, false)
            .expect("resolve reachable worker");

        assert!(table.reachability.contains("temporal"));
        assert!(!table.reachability.contains("postgres"));
        assert!(
            table
                .guard_outcomes
                .iter()
                .any(|outcome| { outcome.guard == GuardCode::SharedTemporalRefused })
        );
        assert!(
            !table
                .guard_outcomes
                .iter()
                .any(|outcome| { outcome.guard == GuardCode::MigrationAgainstSharedDataRefused })
        );
    }

    fn generated_config_table(blob_mode: BindingMode) -> BindingTable {
        let mut config = workspace_config();
        config
            .bindings
            .get_mut("api")
            .expect("api fixture")
            .consumes = vec!["blob".to_owned()];
        let mut selections = ModeSelections::default();
        selections.flags.insert("blob".to_owned(), blob_mode);
        selections
            .flags
            .insert("api".to_owned(), BindingMode::Local);
        resolve_modes(&config, "feature/generated-config", &selections, false)
            .expect("resolve generated-config modes")
    }

    fn write_source_service_config(repository: &Path) -> PathBuf {
        fs::create_dir_all(repository).expect("create member repository");
        fs::create_dir_all(repository.join(".git")).expect("mark member repository");
        let source = repository.join(SERVICE_CONFIG_SOURCE_FILE);
        fs::write(
            &source,
            "infrastructure:\n  database:\n    tier: customer\n  storage:\n    tier: customer\n    access_key: ${S3_ACCESS_KEY}\nlogging:\n  level: info\n",
        )
        .expect("write committed service config");
        source
    }

    fn resolved_default_table(config: &WorkspaceConfig) -> BindingTable {
        let mut config = config.clone();
        config
            .bindings
            .get_mut("api")
            .expect("api fixture")
            .consumes = vec![
            "postgres".to_owned(),
            "redis".to_owned(),
            "blob".to_owned(),
            "temporal".to_owned(),
        ];
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Local)]),
            env: BTreeMap::new(),
        };
        resolve_modes(&config, "feature/env-layers", &selections, false)
            .expect("resolve default table")
    }

    fn tooling_bundle() -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "XATA_PREPROD_RO_URL".to_owned(),
                "postgres://readonly:top-secret@xata.example/platform".to_owned(),
            ),
            (
                "REPOBOX_WORKSPACE_MASTER_KEY".to_owned(),
                "workspace-master-value".to_owned(),
            ),
        ])
    }

    const STATUS_PRIVATE_SENTINEL: &str = "private-status-sentinel-should-never-serialize";

    fn status_table_with_private_metadata() -> BindingTable {
        BindingTable {
            workspace: "status-workspace".to_owned(),
            environment: "feature/status".to_owned(),
            bindings: vec![ResolvedBinding {
                wire: StackBinding {
                    name: "api".to_owned(),
                    member: Some("backend".to_owned()),
                    kind: BindingKind::Code,
                    mode: BindingMode::Local,
                    mode_source: ModeSource::Guard,
                    url: None,
                    health: None,
                    namespace: None,
                    guard: Some(GuardApplication {
                        code: GuardCode::SharedTemporalRefused,
                        forced_mode: BindingMode::Local,
                        requested_mode: Some(BindingMode::Shared),
                        reason: "shared temporal is unsafe for local workers".to_owned(),
                        override_command: None,
                    }),
                    publishes: BTreeMap::new(),
                    image_digest: None,
                },
                role: Some(BindingRole::Http),
                consumes: vec![STATUS_PRIVATE_SENTINEL.to_owned()],
                local_exec_complete: true,
                state_local: None,
                publish_templates: BTreeMap::from([(
                    "PRIVATE_TEMPLATE".to_owned(),
                    STATUS_PRIVATE_SENTINEL.to_owned(),
                )]),
                attachment_env: BTreeMap::from([(
                    "PRIVATE_ENV".to_owned(),
                    AttachmentConfig::Code(EnvValueConfig {
                        value: Some(STATUS_PRIVATE_SENTINEL.to_owned()),
                        generated: None,
                        build_arg: true,
                    }),
                )]),
                build_arg_names: BTreeSet::from([STATUS_PRIVATE_SENTINEL.to_owned()]),
                off_tier_override: None,
            }],
            isolation: IsolationPlan {
                namespace: "rbx-status".to_owned(),
                namespace_env: BTreeMap::from([(
                    "REDIS_KEY_PREFIX".to_owned(),
                    "rbx-status".to_owned(),
                )]),
            },
            reachability: StateReachability {
                nodes: BTreeSet::from(["api".to_owned()]),
                local_states: BTreeSet::new(),
            },
            guard_outcomes: Vec::new(),
            overridden_guards: Vec::new(),
            hosted_runtime: None,
            hosted_runtime_observed: None,
        }
    }

    #[test]
    fn stack_status_from_table_preserves_wire_state_and_strips_private_metadata() {
        let table = status_table_with_private_metadata();
        let observations = BTreeMap::from([(
            "api".to_owned(),
            BindingObservation {
                health: BindingHealth::Healthy,
                pid: Some(4242),
                detail: Some("ready".to_owned()),
            },
        )]);

        let status = stack_status_from_table(&table, &observations);

        assert_eq!(status.workspace, "status-workspace");
        assert_eq!(status.environment, "feature/status");
        assert_eq!(status.isolation.namespace, "rbx-status");
        let binding = &status.bindings[0];
        assert_eq!(binding.binding.mode, BindingMode::Local);
        assert_eq!(binding.binding.mode_source, ModeSource::Guard);
        assert_eq!(
            binding.binding.guard.as_ref().map(|guard| guard.code),
            Some(GuardCode::SharedTemporalRefused)
        );
        assert_eq!(binding.health_state, BindingHealth::Healthy);
        assert_eq!(binding.pid, Some(4242));
        assert_eq!(binding.detail.as_deref(), Some("ready"));

        let json = serde_json::to_value(&status).expect("serialize stack status");
        let row = json["bindings"][0]
            .as_object()
            .expect("status binding object");
        for nullable in ["url", "health", "namespace"] {
            assert!(
                row.contains_key(nullable),
                "missing explicit-null {nullable}"
            );
            assert!(row[nullable].is_null(), "{nullable} must serialize as null");
        }
        for internal in [
            "role",
            "consumes",
            "has_local_recipe",
            "publish_templates",
            "attachment_env",
            "build_arg_names",
            "off_tier_override",
        ] {
            assert!(
                !row.contains_key(internal),
                "leaked internal field {internal}"
            );
        }
        assert!(!json.to_string().contains(STATUS_PRIVATE_SENTINEL));
    }

    #[test]
    fn stack_status_from_table_defaults_to_unknown_and_explicit_null_observations() {
        let status =
            stack_status_from_table(&status_table_with_private_metadata(), &BTreeMap::new());
        let row = serde_json::to_value(&status.bindings[0]).expect("serialize status row");

        assert_eq!(row["health_state"], "unknown");
        for nullable in ["pid", "detail"] {
            assert!(
                row.get(nullable).is_some(),
                "missing explicit-null {nullable}"
            );
            assert!(row[nullable].is_null(), "{nullable} must serialize as null");
        }
    }

    #[test]
    fn stack_status_json_uses_ax3_wire_shape() {
        let status =
            stack_status_from_table(&status_table_with_private_metadata(), &BTreeMap::new());
        let envelope = SuccessEnvelope::new("stack status", status);
        let json = serde_json::to_value(&envelope).expect("serialize status envelope");
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["command"], "stack status");

        let committed: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/schemas/stack-status-v1.json"
        )))
        .expect("parse committed stack status schema");
        let generated = serde_json::to_value(schemars::schema_for!(StackStatus))
            .expect("serialize generated stack status schema");
        assert_eq!(generated, committed, "AX-3 stack status schema drifted");

        let data = json["data"].as_object().expect("status data object");
        let schema_properties = committed["properties"]
            .as_object()
            .expect("schema root properties");
        assert_eq!(
            data.keys().collect::<BTreeSet<_>>(),
            schema_properties.keys().collect::<BTreeSet<_>>()
        );
        let row = json["data"]["bindings"][0]
            .as_object()
            .expect("status binding object");
        let row_properties = committed["$defs"]["StackStatusBinding"]["properties"]
            .as_object()
            .expect("status binding schema properties");
        assert_eq!(
            row.keys().collect::<BTreeSet<_>>(),
            row_properties.keys().collect::<BTreeSet<_>>()
        );
        let _: StackStatus =
            serde_json::from_value(json["data"].clone()).expect("deserialize AX-3 status data");
        assert!(!json.to_string().contains(STATUS_PRIVATE_SENTINEL));
    }

    #[test]
    fn stack_list_json_uses_the_local_inventory_shape() {
        let list = StackList {
            workspace: "demo".to_owned(),
            environment: "sandbox-demo".to_owned(),
            running: false,
            runtime: None,
        };
        let envelope = SuccessEnvelope::new("stack list", list);
        let json = serde_json::to_value(&envelope).expect("serialize list envelope");
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["command"], "stack list");
        assert_eq!(
            json["data"],
            serde_json::json!({
                "workspace": "demo",
                "environment": "sandbox-demo",
                "running": false,
                "runtime": null
            })
        );

        let committed: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/schemas/stack-list-v1.json"
        )))
        .expect("parse committed stack list schema");
        let generated = serde_json::to_value(schemars::schema_for!(StackList))
            .expect("serialize generated stack list schema");
        assert_eq!(generated, committed, "stack list schema drifted");
        let data = json["data"].as_object().expect("list data object");
        let schema_properties = committed["properties"]
            .as_object()
            .expect("schema root properties");
        assert_eq!(
            data.keys().collect::<BTreeSet<_>>(),
            schema_properties.keys().collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn local_list_treats_missing_and_dead_state_as_not_running() {
        let directory = tempdir().expect("create temporary state directory");
        let state_path = directory.path().join("stack/state.json");
        assert!(
            super::read_stack_state_if_present(&state_path)
                .expect("missing state is not an error")
                .is_none()
        );

        let status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000009".to_owned(),
            launch_complete: true,
            status,
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "0".repeat(64),
                phase: super::PersistedProcessPhase::Running,
                supervisor_pid: Some(4242),
                process_group_id: Some(4242),
                supervisor_start_identity: Some("linux-starttime:123".to_owned()),
                workload_pid: Some(4243),
                workload_start_identity: Some("linux-starttime:124".to_owned()),
                started_at_unix_ms: Some(1),
                native_control: None,
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 2,
        };
        assert!(
            !super::local_supervised_stack_is_running(&state)
                .expect("dead recorded pids are not running")
        );

        let mut leftover = state_with_compose_cleanup_authority();
        leftover.launch_complete = true;
        leftover.processes = state.processes;
        leftover.runtimes[0].cleanup_complete = false;
        assert!(
            !super::local_supervised_stack_is_running(&leftover)
                .expect("incomplete cleanup without a live supervisor is not running")
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_running_includes_orphaned_live_exact_workloads() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec sleep 60")
            .spawn()
            .expect("spawn orphaned workload");
        let pid = child.id();
        let identity = match super::process_start_identity(pid) {
            Ok(identity) => identity,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("workload identity: {error}");
            }
        };
        let status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-00000000000c".to_owned(),
            launch_complete: true,
            status,
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "0".repeat(64),
                phase: super::PersistedProcessPhase::Running,
                supervisor_pid: Some(4242),
                process_group_id: Some(4242),
                supervisor_start_identity: Some("linux-starttime:123".to_owned()),
                workload_pid: Some(pid),
                workload_start_identity: Some(identity),
                started_at_unix_ms: Some(1),
                native_control: None,
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 2,
        };
        let running = super::local_supervised_stack_is_running(&state);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            running.expect("orphaned LiveExact workload is still a running stack"),
            "a live workload must keep stack list running after the supervisor is gone"
        );
    }

    #[test]
    fn compose_only_and_image_only_stacks_persist_no_native_supervisors() {
        let context = workspace();
        let compose_only = state_with_compose_cleanup_authority();
        assert!(
            compose_only.processes.is_empty(),
            "Compose-only stacks do not journal Native supervisors"
        );
        assert!(
            !super::local_supervised_stack_is_running(&compose_only)
                .expect("empty processes are not a live Native stack")
        );
        assert!(
            super::persisted_compose_supervisor(&context, &compose_only)
                .expect("rebuild Compose driver from persisted runtimes")
                .is_some()
        );

        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let mut context = workspace();
        with_api_image(&mut context.config, digest);
        let mut status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        status.bindings[0].binding.mode = BindingMode::Image;
        let image_without_digest = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-00000000000a".to_owned(),
            launch_complete: true,
            status: status.clone(),
            processes: Vec::new(),
            runtimes: Vec::new(),
            recorded_at_unix_ms: 3,
        };
        assert!(
            super::image_runtime_from_persisted_status(&context, &image_without_digest.status)
                .expect("image mode without a digest was never started")
                .is_none()
        );

        status.bindings[0].binding.image_digest = Some(digest.to_owned());
        let image_only = super::PersistedStackState {
            status,
            ..image_without_digest
        };
        assert!(
            image_only.processes.is_empty() && image_only.runtimes.is_empty(),
            "image-only stacks persist digest-pinned bindings, not Native or Compose journals"
        );
        assert!(
            !super::local_supervised_stack_is_running(&image_only)
                .expect("recorded image digest is leftover metadata, not liveness")
        );
        assert!(
            super::image_runtime_from_persisted_status(&context, &image_only.status)
                .expect("reconstruct image runtime from the persisted digest")
                .is_some()
        );
    }

    #[test]
    fn list_inventory_inspects_image_runtime_after_manifest_image_block_is_gone() {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let context = workspace();
        let mut status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        status.bindings[0].binding.name = "API_Service".to_owned();
        status.bindings[0].binding.mode = BindingMode::Image;
        status.bindings[0].binding.image_digest = Some(digest.to_owned());

        let error = super::image_runtime_from_persisted_status(&context, &status)
            .expect_err("down still refuses when the manifest no longer describes the image");
        assert_eq!(error.code, "image_reference_incomplete");

        assert!(
            super::image_runtime_for_local_inventory(&context, &status)
                .expect(
                    "list reconstructs the persisted image project without the current image block"
                )
                .is_some(),
            "uppercase / underscore binding names must not become the OCI repository"
        );
    }

    #[cfg(unix)]
    fn fake_compose_ps_docker(state: &str) -> (tempfile::TempDir, PathBuf) {
        let script = format!(
            "#!/bin/sh\nset -eu\ncat >/dev/null\ncase \" $* \" in\n  *\" ps \"*)\n    printf '%s\\n' '{{\"Service\":\"api\",\"State\":\"{state}\",\"Health\":\"\"}}'\n    ;;\nesac\nexit 0\n"
        );
        let temporary = tempdir().expect("fake docker directory");
        let docker = temporary.path().join("docker");
        fs::write(&docker, script).expect("write fake docker");
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).expect("chmod fake docker");
        (temporary, docker)
    }

    #[cfg(unix)]
    fn image_only_list_state() -> (
        tempfile::TempDir,
        WorkspaceContext,
        super::PersistedStackState,
    ) {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let directory = tempdir().expect("workspace tempdir");
        let manifest = directory.path().join("repobox.workspace.yml");
        fs::write(&manifest, WORKSPACE_FIXTURE).expect("write workspace fixture");
        let mut context = WorkspaceContext::load(directory.path()).expect("load workspace context");
        with_api_image(&mut context.config, digest);
        let mut status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        status.bindings[0].binding.mode = BindingMode::Image;
        status.bindings[0].binding.image_digest = Some(digest.to_owned());
        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-00000000000b".to_owned(),
            launch_complete: true,
            status,
            processes: Vec::new(),
            runtimes: Vec::new(),
            recorded_at_unix_ms: 4,
        };
        (directory, context, state)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_running_follows_live_compose_ps_not_recorded_metadata() {
        let (_workspace, context, state) = image_only_list_state();
        assert!(
            !super::local_supervised_stack_is_running(&state)
                .expect("image-only state has no Native supervisors")
        );

        let (_keep_running, running_docker) = fake_compose_ps_docker("running");
        let running = super::image_runtime_from_persisted_status(&context, &state.status)
            .expect("reconstruct image runtime")
            .expect("digest-pinned image binding")
            .with_docker_program(&running_docker);
        assert!(
            super::runtime_inspect_is_running(None, Some(&running))
                .await
                .expect("live compose ps running")
        );

        let (_keep_exited, exited_docker) = fake_compose_ps_docker("exited");
        let exited = super::image_runtime_from_persisted_status(&context, &state.status)
            .expect("reconstruct image runtime")
            .expect("digest-pinned image binding")
            .with_docker_program(&exited_docker);
        assert!(
            !super::runtime_inspect_is_running(None, Some(&exited))
                .await
                .expect("exited compose ps is not running")
        );
    }

    #[test]
    fn persisted_stack_state_is_secret_free() {
        let status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            launch_complete: true,
            status,
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "0".repeat(64),
                phase: super::PersistedProcessPhase::Running,
                supervisor_pid: Some(4242),
                process_group_id: Some(4242),
                supervisor_start_identity: Some("linux-starttime:123".to_owned()),
                workload_pid: Some(4243),
                workload_start_identity: Some("linux-starttime:124".to_owned()),
                started_at_unix_ms: Some(1),
                native_control: None,
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 2,
        };
        let value = serde_json::to_value(&state).expect("serialize persisted state");
        assert_eq!(
            value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "processes",
                "runtimes",
                "recorded_at_unix_ms",
                "state_version",
                "status",
                "launch_complete",
                "invocation_id",
            ])
        );
        let serialized = value.to_string();
        for forbidden in [
            STATUS_PRIVATE_SENTINEL,
            "attachment_env",
            "build_arg_names",
            "environment_variables",
            "argv",
            "secret",
        ] {
            assert!(!serialized.contains(forbidden), "persisted {forbidden}");
        }
    }

    /// State kept because an image container is still running must be state
    /// `stack down` can actually act on: `stack down` proves ownership of every
    /// journaled supervisor before it reaches the container, and the
    /// supervisors this invocation just stopped can no longer be proven.
    #[test]
    fn retained_state_after_a_failed_image_stop_is_actionable() {
        let directory = tempdir().expect("create temporary state directory");
        let state_path = directory.path().join("stack/state.json");
        let status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        let stopped = super::PersistedProcessState {
            binding: "api".to_owned(),
            launch_token_sha256: "0".repeat(64),
            phase: super::PersistedProcessPhase::Running,
            supervisor_pid: Some(4242),
            process_group_id: Some(4242),
            supervisor_start_identity: Some("linux-starttime:123".to_owned()),
            workload_pid: Some(4243),
            workload_start_identity: Some("linux-starttime:124".to_owned()),
            started_at_unix_ms: Some(3),
            native_control: None,
        };
        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000003".to_owned(),
            launch_complete: true,
            status,
            processes: vec![stopped],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 1,
        };
        let identity = state.invocation_identity();
        super::with_stack_lock(&state_path, || {
            super::write_stack_state(&state_path, &state)
        })
        .expect("write launched invocation");

        super::forget_registered_processes(&state_path, &identity)
            .expect("forget stopped supervisor records");

        let retained = super::with_stack_lock(&state_path, || super::read_stack_state(&state_path))
            .expect("state survives so the container can still be stopped");
        assert!(
            retained.processes.is_empty(),
            "a gone supervisor left in the journal makes `stack down` refuse before the container"
        );
        assert_eq!(
            retained.invocation_identity(),
            identity,
            "forgetting supervisors must not orphan the state from its owner"
        );
        assert!(
            !retained.status.bindings.is_empty(),
            "the binding rows `stack down` stops image containers from must survive"
        );
        assert!(
            super::with_stack_lock(&state_path, || {
                super::remove_stack_state_if_invocation_matches(&state_path, &identity)
            })
            .expect("owner removes the retained state after a successful retry")
        );
    }

    /// The local-state supervisor owns the `provider_branch_name` Compose
    /// project under a managed start. An image-binding start is unmanaged and
    /// therefore passes `--remove-orphans`, so sharing that project would make
    /// `stack up` with an image binding prune the local state containers the
    /// image Compose file never declares.
    #[test]
    fn image_bindings_do_not_share_the_local_state_compose_project() {
        let context = workspace();
        let environment = "preprod";
        let local_states = super::provider_branch_name(context.config.workspace.id, environment)
            .expect("local-state Compose project");
        let image = super::image_binding_project_name(&context, environment)
            .expect("image-binding Compose project");
        assert_ne!(
            local_states, image,
            "an unmanaged image start would orphan-prune the local state containers"
        );
        assert!(
            image.starts_with(&local_states),
            "image containers must stay inside this workspace and environment's namespace"
        );
    }

    fn state_with_compose_cleanup_authority() -> super::PersistedStackState {
        let status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        let authority = repobox_process::RuntimeCleanupAuthority {
            schema_version: 1,
            declared_externals: vec![repobox_process::RuntimeDeclaredExternal {
                kind: repobox_process::RuntimeResourceKind::Network,
                engine_name: "shared-network".to_owned(),
            }],
            ownership_projection_sha256: "a".repeat(64),
        };
        super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            launch_complete: false,
            status,
            processes: Vec::new(),
            runtimes: vec![super::PersistedRuntimeState {
                name: "rbx-test".to_owned(),
                member: "workspace".to_owned(),
                driver: "compose".to_owned(),
                cleanup_identity: repobox_process::RuntimeCleanupIdentity::new(
                    "00000000-0000-4000-8000-000000000001",
                    "rbx-test",
                    "compose",
                    "rbx-test",
                    Some(authority),
                )
                .unwrap(),
                cleanup_report: repobox_process::RuntimeCleanupReport::default(),
                cleanup_complete: false,
            }],
            recorded_at_unix_ms: 1,
        }
    }

    #[tokio::test]
    async fn cleanup_report_is_retained_until_exact_owned_resources_are_absent() {
        let directory = tempdir().expect("create temporary state directory");
        let state_path = directory.path().join("stack/state.json");
        let mut state = state_with_compose_cleanup_authority();
        state.runtimes[0]
            .cleanup_report
            .remaining
            .push(repobox_process::RuntimeOwnedResource {
                kind: repobox_process::RuntimeResourceKind::Volume,
                engine_name: "rbx-test-data".to_owned(),
                immutable_id: None,
                disposition: repobox_process::RuntimeResourceDisposition::Owned,
                reason: Some("exact-owned volume remains".to_owned()),
            });
        super::write_stack_state(&state_path, &state).expect("persist incomplete cleanup report");

        let retained =
            super::read_stack_state(&state_path).expect("reload retained cleanup report");
        assert_eq!(retained.runtimes[0].cleanup_report.remaining.len(), 1);
        assert!(
            state_path.exists(),
            "incomplete cleanup removed its journal"
        );
        let error = super::ensure_stack_state_absent(&state_path)
            .await
            .expect_err("incomplete exact-owned cleanup must retain state");
        assert_eq!(error.code, "stack_state_invalid");
        assert!(state_path.exists());

        state.runtimes[0].cleanup_report.remaining.clear();
        state.runtimes[0].cleanup_complete = true;
        super::write_stack_state(&state_path, &state).expect("persist complete cleanup report");
        super::ensure_stack_state_absent(&state_path)
            .await
            .expect("fully absent exact-owned resources allow stale intent cleanup");
        assert!(!state_path.exists());
    }

    #[tokio::test]
    async fn compose_cleanup_authority_is_fsynced_and_immutable_across_retry() {
        let directory = tempdir().expect("create temporary state directory");
        let state_path = directory.path().join("stack/state.json");
        let manifest_path = directory.path().join("repobox.workspace.yml");
        let generated_path = directory.path().join("compose.generated.yml");
        fs::write(&manifest_path, "original manifest").unwrap();
        fs::write(&generated_path, "original generated project").unwrap();
        let state = state_with_compose_cleanup_authority();
        let stages = Mutex::new(Vec::new());
        super::persist_stack_state_before_runtime_start(
            &state_path,
            &state,
            &|stage| stages.lock().unwrap().push(stage),
            async { Ok(()) },
            async {
                stages.lock().unwrap().push("docker_start");
                Ok::<(), repobox_core::RepoboxError>(())
            },
        )
        .await
        .expect("persist cleanup authority")
        .expect("start after durable inspect");
        assert_eq!(
            *stages.lock().unwrap(),
            [
                "file_sync",
                "atomic_replace",
                "directory_sync",
                "pre_start_inspection",
                "docker_start"
            ]
        );

        let foreign_stages = Mutex::new(Vec::new());
        let mut start_argv: Vec<Vec<String>> = Vec::new();
        let foreign = super::persist_stack_state_before_runtime_start(
            &state_path,
            &state,
            &|stage| foreign_stages.lock().unwrap().push(stage),
            async {
                Err(repobox_process::cleanup_identity_ambiguous(
                    "same-project container `foreign` does not carry the complete durable ownership tuple",
                ))
            },
            async {
                start_argv.push(vec![
                    "up".to_owned(),
                    "--detach".to_owned(),
                    "--remove-orphans".to_owned(),
                ]);
                Ok::<(), repobox_core::RepoboxError>(())
            },
        )
        .await
        .expect_err("foreign same-project orphan must block start");
        assert_eq!(foreign.code, "compose_cleanup_identity_ambiguous");
        assert!(start_argv.is_empty(), "foreign orphan invoked Docker start");
        assert_eq!(
            *foreign_stages.lock().unwrap(),
            [
                "file_sync",
                "atomic_replace",
                "directory_sync",
                "pre_start_inspection",
            ]
        );

        let resume_stages = Mutex::new(Vec::new());
        super::persist_stack_state_before_runtime_start(
            &state_path,
            &state,
            &|stage| resume_stages.lock().unwrap().push(stage),
            async { Ok(()) },
            async {
                start_argv.push(vec!["up".to_owned(), "--detach".to_owned()]);
                Ok::<(), repobox_core::RepoboxError>(())
            },
        )
        .await
        .expect("exact-identity resume")
        .expect("authorized start");
        assert_eq!(start_argv, [vec!["up".to_owned(), "--detach".to_owned()]]);
        assert!(
            start_argv
                .iter()
                .all(|argv| !argv.iter().any(|flag| flag.contains("remove-orphans"))),
            "authorized resume requested orphan pruning"
        );
        assert_eq!(
            *resume_stages.lock().unwrap(),
            [
                "file_sync",
                "atomic_replace",
                "directory_sync",
                "pre_start_inspection",
            ]
        );

        let durable = super::read_stack_state(&state_path).unwrap().runtimes[0]
            .cleanup_identity
            .clone();
        fs::write(&manifest_path, "renamed external and new exclusion").unwrap();
        fs::write(&generated_path, "mutated generated project").unwrap();
        let reloaded = super::read_stack_state(&state_path).unwrap().runtimes[0]
            .cleanup_identity
            .clone();
        assert_eq!(
            reloaded, durable,
            "mutable inputs broadened durable authority"
        );

        let mut legacy = state.clone();
        legacy.runtimes[0].cleanup_identity.authority = None;
        fs::write(&state_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let error = super::read_stack_state(&state_path).unwrap_err();
        assert_eq!(error.code, "compose_cleanup_identity_ambiguous");

        let mut native = state.clone();
        native.runtimes[0].name = "api".to_owned();
        native.runtimes[0].member = "api".to_owned();
        native.runtimes[0].driver = "native".to_owned();
        native.runtimes[0].cleanup_identity = repobox_process::RuntimeCleanupIdentity::new(
            &native.invocation_id,
            "api",
            "native",
            "api",
            None,
        )
        .unwrap();
        super::validate_persisted_state(&native).expect("legacy-compatible Native state");
        native.runtimes.clear();
        super::validate_persisted_state(&native).expect("absent runtime state remains compatible");
    }

    fn assert_old_cleanup_preserves_replacement_journal() {
        let directory = tempdir().expect("create temporary state directory");
        let state_path = directory.path().join("stack/state.json");
        let status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        let old = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            launch_complete: false,
            status: status.clone(),
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "0".repeat(64),
                phase: super::PersistedProcessPhase::Pending,
                supervisor_pid: None,
                process_group_id: None,
                supervisor_start_identity: None,
                workload_pid: None,
                workload_start_identity: None,
                started_at_unix_ms: None,
                native_control: None,
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 1,
        };
        let replacement = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000002".to_owned(),
            launch_complete: false,
            status,
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "1".repeat(64),
                phase: super::PersistedProcessPhase::Pending,
                supervisor_pid: None,
                process_group_id: None,
                supervisor_start_identity: None,
                workload_pid: None,
                workload_start_identity: None,
                started_at_unix_ms: None,
                native_control: None,
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 2,
        };
        let old_identity = old.invocation_identity();
        let mut progressed_old = old.clone();
        progressed_old.launch_complete = true;
        progressed_old.processes[0].phase = super::PersistedProcessPhase::Running;
        progressed_old.processes[0].supervisor_pid = Some(4242);
        progressed_old.processes[0].process_group_id = Some(4242);
        progressed_old.processes[0].supervisor_start_identity =
            Some("linux-starttime:123".to_owned());
        progressed_old.processes[0].workload_pid = Some(4243);
        progressed_old.processes[0].workload_start_identity =
            Some("linux-starttime:124".to_owned());
        progressed_old.processes[0].started_at_unix_ms = Some(3);
        assert_eq!(
            old_identity,
            progressed_old.invocation_identity(),
            "lifecycle transitions changed the invocation identity"
        );
        progressed_old.processes.clear();
        assert_eq!(
            old_identity,
            progressed_old.invocation_identity(),
            "supervisor unregister changed the invocation identity"
        );

        super::with_stack_lock(&state_path, || super::write_stack_state(&state_path, &old))
            .expect("write old invocation");
        // This deterministic replacement models a second `stack up` winning
        // the state lock after the old cleanup released it to wait for exit.
        super::with_stack_lock(&state_path, || {
            super::write_stack_state(&state_path, &replacement)
        })
        .expect("install replacement invocation");

        let removed = super::with_stack_lock(&state_path, || {
            super::remove_stack_state_if_invocation_matches(&state_path, &old_identity)
        })
        .expect("compare-and-remove old invocation");
        assert!(!removed, "old cleanup removed the replacement journal");
        assert_eq!(
            super::with_stack_lock(&state_path, || { super::read_stack_state(&state_path) })
                .expect("replacement journal remains")
                .invocation_identity(),
            replacement.invocation_identity()
        );

        let replacement_identity = replacement.invocation_identity();
        assert!(
            super::with_stack_lock(&state_path, || {
                super::remove_stack_state_if_invocation_matches(&state_path, &replacement_identity)
            })
            .expect("remove owned replacement invocation")
        );
        assert!(!state_path.exists());
    }

    #[test]
    fn failed_launch_cleanup_does_not_delete_replacement_journal() {
        assert_old_cleanup_preserves_replacement_journal();
    }

    #[test]
    fn stack_down_cleanup_does_not_delete_replacement_journal() {
        assert_old_cleanup_preserves_replacement_journal();
    }

    #[test]
    fn natural_exit_cleanup_does_not_delete_replacement_journal() {
        assert_old_cleanup_preserves_replacement_journal();
    }

    #[test]
    fn empty_invocations_in_the_same_millisecond_have_distinct_identities() {
        let status = super::sanitize_status(stack_status_from_table(
            &status_table_with_private_metadata(),
            &BTreeMap::new(),
        ));
        let first = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            launch_complete: false,
            status: status.clone(),
            processes: Vec::new(),
            runtimes: Vec::new(),
            recorded_at_unix_ms: 1,
        };
        let second = super::PersistedStackState {
            invocation_id: "00000000-0000-4000-8000-000000000002".to_owned(),
            ..first.clone()
        };

        assert_ne!(first.invocation_identity(), second.invocation_identity());
        super::validate_persisted_state(&first).expect("first empty invocation is valid");
        super::validate_persisted_state(&second).expect("second empty invocation is valid");
    }

    #[test]
    fn stack_state_reservation_is_same_inode_and_exclusive() {
        let directory = tempdir().expect("create temporary state directory");
        let state_path = directory.path().join("stack/state.json");

        let first = super::StackStateReservation::acquire(&state_path)
            .expect("first up reserves stack state");
        let lock_path = directory.path().join("stack/state.lock");
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&lock_path).expect("lock metadata").ino()
        };
        let error = super::StackStateReservation::acquire_without_waiting(&state_path)
            .err()
            .expect("concurrent up must be rejected");
        assert_eq!(error.code, "stack_state_invalid");

        drop(first);
        let mut second = super::StackStateReservation::acquire(&state_path)
            .expect("reservation is released when the first attempt exits");
        second.release();
        assert!(lock_path.exists(), "persistent lock inode was removed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(&lock_path).expect("lock metadata").ino(),
                inode
            );
        }
    }

    #[test]
    fn live_launch_coordinator_blocks_pending_journal_reclaim() {
        let directory = tempdir().expect("create temporary state directory");
        let state_path = directory.path().join("stack/state.json");

        let first = super::StackLaunchReservation::acquire(&state_path)
            .expect("first coordinator reserves the launch window");
        let lock_path = directory.path().join("stack/state.launch.lock");
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = fs::metadata(&lock_path).expect("launch lock metadata");
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            metadata.ino()
        };
        let error = super::StackLaunchReservation::acquire_without_waiting(&state_path)
            .err()
            .expect("a live coordinator must block pending-journal reclaim");
        assert_eq!(error.code, "stack_state_invalid");

        drop(first);
        let second = super::StackLaunchReservation::acquire(&state_path)
            .expect("coordinator exit releases the launch window");
        drop(second);
        assert!(lock_path.exists(), "persistent launch lock was removed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                fs::metadata(&lock_path)
                    .expect("launch lock metadata")
                    .ino(),
                inode
            );
        }
    }

    #[test]
    fn stack_state_lock_contention_is_bounded_and_recoverable() {
        stack_state_reservation_is_same_inode_and_exclusive();
    }

    #[cfg(unix)]
    #[test]
    fn leader_exit_does_not_hide_surviving_process_group_members() {
        let directory = tempdir().expect("create descendant marker directory");
        let leader_ready = directory.path().join("leader.ready");
        let descendant_ready = directory.path().join("descendant.ready");
        let mut group = TestProcessGroup::spawn(&leader_ready, &descendant_ready);
        TestProcessGroup::wait_until_ready(&leader_ready, "leader");
        TestProcessGroup::wait_until_ready(&descendant_ready, "descendant");

        group.signal_group(nix::sys::signal::Signal::SIGTERM);
        assert!(group.wait_for_leader().success());
        group.assert_group_is_alive();
        group.cleanup();
    }

    #[cfg(unix)]
    #[test]
    fn missing_leader_never_authorizes_signalling_surviving_descendants() {
        let directory = tempdir().expect("create descendant marker directory");
        let leader_ready = directory.path().join("leader.ready");
        let descendant_ready = directory.path().join("descendant.ready");
        let mut group = TestProcessGroup::spawn(&leader_ready, &descendant_ready);
        TestProcessGroup::wait_until_ready(&leader_ready, "leader");
        TestProcessGroup::wait_until_ready(&descendant_ready, "descendant");
        let leader_pid = group.id;
        let recorded = super::PersistedProcessState {
            binding: "api".to_owned(),
            launch_token_sha256: "0".repeat(64),
            phase: super::PersistedProcessPhase::Running,
            supervisor_pid: Some(u32::try_from(leader_pid).expect("positive leader pid")),
            process_group_id: Some(leader_pid),
            supervisor_start_identity: Some(
                super::process_start_identity(
                    u32::try_from(leader_pid).expect("positive leader pid"),
                )
                .expect("record leader identity"),
            ),
            workload_pid: Some(u32::try_from(leader_pid).expect("positive leader pid")),
            workload_start_identity: Some(
                super::process_start_identity(
                    u32::try_from(leader_pid).expect("positive leader pid"),
                )
                .expect("record workload identity"),
            ),
            started_at_unix_ms: Some(1),
            native_control: None,
        };

        group.signal_leader(nix::sys::signal::Signal::SIGTERM);
        assert!(group.wait_for_leader().success());

        let error = super::verify_persisted_process_owner(&recorded)
            .expect_err("missing recorded leader must fail closed");
        assert_eq!(error.code, "stack_state_invalid");
        group.assert_group_is_alive();
        group.cleanup();
    }

    #[cfg(unix)]
    #[test]
    fn unreaped_exited_child_has_no_readable_start_identity() {
        // The child is deliberately never reaped, so it stays a zombie for the whole
        // test: `kill(pid, None)` keeps succeeding against it, and only the platform
        // identity probe can separate it from a live process. A natural exit must read
        // as "gone" on every platform rather than as invalid stack state.
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn short-lived child");
        let pid = child.id();

        let deadline = Instant::now() + PROCESS_GROUP_TEST_DEADLINE;
        loop {
            let observed = super::observed_process_start_identity(pid);
            if matches!(observed, Ok(None)) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the unreaped child kept a readable start identity: {observed:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        child.wait().expect("reap the short-lived child");
    }

    #[test]
    fn only_a_no_such_process_libproc_failure_reports_a_missing_process() {
        // Guards the macOS identity contract at the level that can be tested anywhere:
        // provoking a non-ESRCH `pidinfo` failure against a live pid is not something a
        // test can arrange portably (or reliably at all), so the distinction is covered
        // here on the failure string libproc actually produces.
        assert!(super::libproc_error_is_no_such_process(
            "return code = 0, errno = 3, message = 'No such process'"
        ));

        // Anything else leaves the process state unknown and must stay fatal, including
        // an errno that merely starts with the ESRCH digits.
        assert!(!super::libproc_error_is_no_such_process(
            "return code = 0, errno = 1, message = 'Operation not permitted'"
        ));
        assert!(!super::libproc_error_is_no_such_process(
            "return code = 0, errno = 35, message = 'Resource temporarily unavailable'"
        ));
        assert!(!super::libproc_error_is_no_such_process(
            "return code = -1, errno = -1, message = 'Unknown error: -1'"
        ));

        // The message text alone must never be enough: it comes from `strerror`.
        assert!(!super::libproc_error_is_no_such_process("No such process"));
    }

    #[cfg(unix)]
    fn registered_test_process(leader_pid: i32) -> super::PersistedProcessState {
        let pid = u32::try_from(leader_pid).expect("positive leader pid");
        super::PersistedProcessState {
            binding: "api".to_owned(),
            launch_token_sha256: "0".repeat(64),
            phase: super::PersistedProcessPhase::SupervisorRegistered,
            supervisor_pid: Some(pid),
            process_group_id: Some(leader_pid),
            supervisor_start_identity: Some(
                super::process_start_identity(pid).expect("record leader identity"),
            ),
            workload_pid: None,
            workload_start_identity: None,
            started_at_unix_ms: None,
            native_control: None,
        }
    }

    #[cfg(unix)]
    fn persisted_test_state(
        processes: Vec<super::PersistedProcessState>,
    ) -> super::PersistedStackState {
        super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-000000000099".to_owned(),
            launch_complete: false,
            status: StackStatus {
                workspace: "test".to_owned(),
                environment: "test".to_owned(),
                bindings: Vec::new(),
                isolation: IsolationPlan {
                    namespace: "test".to_owned(),
                    namespace_env: BTreeMap::new(),
                },
                runtime: None,
            },
            processes,
            runtimes: Vec::new(),
            recorded_at_unix_ms: 1,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gone_supervisor_without_live_group_is_already_stopped() {
        let directory = tempdir().expect("create descendant marker directory");
        let leader_ready = directory.path().join("leader.ready");
        let descendant_ready = directory.path().join("descendant.ready");
        let mut group = TestProcessGroup::spawn(&leader_ready, &descendant_ready);
        TestProcessGroup::wait_until_ready(&leader_ready, "leader");
        TestProcessGroup::wait_until_ready(&descendant_ready, "descendant");
        let recorded = registered_test_process(group.id);
        group.cleanup();

        super::verify_persisted_process_owner(&recorded)
            .expect_err("signaling still requires a live supervisor identity");
        let state = persisted_test_state(vec![recorded]);
        super::stop_persisted_processes(directory.path(), &state)
            .await
            .expect("already-gone supervisor with no live group is stopped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gone_supervisor_does_not_authorize_unproven_descendant_reap() {
        let directory = tempdir().expect("create descendant marker directory");
        let leader_ready = directory.path().join("leader.ready");
        let descendant_ready = directory.path().join("descendant.ready");
        let mut group = TestProcessGroup::spawn(&leader_ready, &descendant_ready);
        TestProcessGroup::wait_until_ready(&leader_ready, "leader");
        TestProcessGroup::wait_until_ready(&descendant_ready, "descendant");
        let recorded = registered_test_process(group.id);

        group.signal_leader(nix::sys::signal::Signal::SIGTERM);
        assert!(group.wait_for_leader().success());

        let state = persisted_test_state(vec![recorded]);
        let error = super::stop_persisted_processes(directory.path(), &state)
            .await
            .expect_err("missing group-guard must not authorize descendant signals");
        assert_eq!(error.code, "stack_state_invalid");
        group.assert_group_is_alive();
        group.cleanup();
    }

    #[test]
    fn layers_apply_base_then_isolation_then_attachment_and_forced_overrides() {
        let mut config = workspace_config();
        config.secrets.overrides.insert(
            "OVERRIDE_SECRET".to_owned(),
            "override-{namespace}-secret".to_owned(),
        );
        let table = resolved_default_table(&config);
        let attachments = expand_templates(&table).expect("expand attachments");
        let base = BTreeMap::from([
            ("NODE_ENV".to_owned(), "production".to_owned()),
            (
                "ALEMBIC_DATABASE_URL".to_owned(),
                "postgres://migration-secret".to_owned(),
            ),
            (
                "NEURA_DB_URL".to_owned(),
                "postgres://direct-secret".to_owned(),
            ),
            ("WORKOS_API_KEY".to_owned(), "workos-secret".to_owned()),
        ]);

        let resolved = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::plain(&base),
            &tooling_bundle(),
            None,
            None,
        )
        .expect("resolve stack environment");

        assert_eq!(resolved.variables["NODE_ENV"], "development");
        assert_eq!(resolved.layers["NODE_ENV"], "attachment");
        assert_eq!(
            resolved.variables["REDIS_KEY_PREFIX"],
            table.isolation.namespace
        );
        assert_eq!(resolved.layers["REDIS_KEY_PREFIX"], "isolation");
        assert_eq!(resolved.variables["REDIS_URL"], "redis://127.0.0.1:16379");
        assert_eq!(resolved.layers["REDIS_URL"], "attachment");
        assert_eq!(resolved.variables["BILLING_PROVIDER"], "null");
        assert_eq!(
            resolved.variables["LANGFUSE_TRACING_ENVIRONMENT"],
            table.isolation.namespace
        );
        assert!(!resolved.variables.contains_key("ALEMBIC_DATABASE_URL"));
        assert!(!resolved.variables.contains_key("NEURA_DB_URL"));
        assert!(
            resolved
                .build_args
                .contains_key("NEXT_SERVER_ACTIONS_ENCRYPTION_KEY")
        );
        let override_secret = resolved.variables["OVERRIDE_SECRET"].clone();
        let redacted = resolved.redactor.redact(&format!(
            "workos-secret postgres://readonly:top-secret@xata.example/platform {override_secret}"
        ));
        assert!(!redacted.contains("workos-secret"));
        assert!(!redacted.contains("top-secret"));
        assert!(!redacted.contains("override-"));
        let child_line = crate::app::redact_runtime_log_line(
            &resolved.redactor,
            &format!("child printed {override_secret}"),
        );
        assert_eq!(child_line, "child printed [REDACTED]");
    }

    fn stack_environment_with(
        variables: BTreeMap<String, String>,
        member_overrides: BTreeMap<String, BTreeMap<String, String>>,
    ) -> StackEnvironment {
        StackEnvironment {
            variables,
            build_args: BTreeMap::new(),
            redactor: repobox_core::redaction::SecretRedactor::default(),
            layers: BTreeMap::new(),
            member_overrides,
            base_sources: BTreeMap::new(),
        }
    }

    fn side(pairs: [(&str, &str); 1]) -> BTreeMap<String, String> {
        pairs
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    #[test]
    fn undeclared_bundle_disagreement_still_fails_closed() {
        let error = merge_side_bundles(
            side([("WORKOS_API_KEY", "backend-key")]),
            side([("WORKOS_API_KEY", "frontend-key")]),
            &BTreeMap::new(),
        )
        .expect_err("an undeclared disagreement must refuse the stack");

        assert_eq!(error.code, "secret_bundle_failed");
        assert!(error.to_string().contains("WORKOS_API_KEY"));
        // Names-only diagnostics: neither value may reach the message.
        assert!(!error.to_string().contains("backend-key"));
        assert!(!error.to_string().contains("frontend-key"));
    }

    #[test]
    fn declared_divergence_keeps_each_side_its_own_value() {
        let (base, divergent) = merge_side_bundles(
            side([("WORKOS_API_KEY", "backend-key")]),
            side([("WORKOS_API_KEY", "frontend-key")]),
            &BTreeMap::from([("WORKOS_API_KEY".to_owned(), "frontend".to_owned())]),
        )
        .expect("a declared divergence is permitted");

        // The shared bundle keeps the backend copy; the frontend copy travels
        // separately, addressed to one member.
        assert_eq!(base["WORKOS_API_KEY"], "backend-key");
        assert_eq!(
            divergent["WORKOS_API_KEY"],
            ("frontend".to_owned(), "frontend-key".to_owned())
        );
    }

    #[test]
    fn declared_divergence_that_agrees_records_nothing() {
        let (base, divergent) = merge_side_bundles(
            side([("WORKOS_API_KEY", "same-key")]),
            side([("WORKOS_API_KEY", "same-key")]),
            &BTreeMap::from([("WORKOS_API_KEY".to_owned(), "frontend".to_owned())]),
        )
        .expect("equal values are never a disagreement");

        assert_eq!(base["WORKOS_API_KEY"], "same-key");
        assert!(divergent.is_empty());
    }

    #[test]
    fn divergent_value_reaches_only_its_member_and_is_redacted() {
        let config = workspace_config();
        let table = resolved_default_table(&config);
        let attachments = expand_templates(&table).expect("expand attachments");
        let base = BTreeMap::from([(
            "WORKOS_API_KEY".to_owned(),
            "backend-workos-secret".to_owned(),
        )]);
        let divergent = BTreeMap::from([(
            "WORKOS_API_KEY".to_owned(),
            ("frontend".to_owned(), "frontend-workos-secret".to_owned()),
        )]);

        let resolved = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::with_divergence(&base, &divergent),
            &tooling_bundle(),
            None,
            None,
        )
        .expect("resolve stack environment");

        // The shared environment — what every other member gets — keeps the
        // backend copy.
        assert_eq!(
            resolved.variables["WORKOS_API_KEY"],
            "backend-workos-secret"
        );
        // Only the declared member is handed the frontend copy.
        assert_eq!(
            resolved.member_overrides["frontend"]["WORKOS_API_KEY"],
            "frontend-workos-secret"
        );
        assert!(!resolved.member_overrides.contains_key("backend"));
        // The redactor is built from the shared bundle, so the divergent copy
        // has to be registered explicitly or it would print in child logs.
        let line = crate::app::redact_runtime_log_line(
            &resolved.redactor,
            "child printed frontend-workos-secret",
        );
        assert_eq!(line, "child printed [REDACTED]");
    }

    /// Divergence chooses between two *bundle* copies, so it must not outrank a
    /// layer that already beat the bundle. A name `secrets.overrides` resolves
    /// wins for everyone, the entitled member included — otherwise declaring a
    /// divergence would silently demote an override back to a bundle value.
    #[test]
    fn a_higher_layer_outranks_divergence_for_every_member() {
        let mut config = workspace_config();
        config
            .secrets
            .overrides
            .insert("WORKOS_API_KEY".to_owned(), "override-wins".to_owned());
        let table = resolved_default_table(&config);
        let attachments = expand_templates(&table).expect("expand attachments");
        let base = BTreeMap::from([("WORKOS_API_KEY".to_owned(), "backend-key".to_owned())]);
        let divergent = BTreeMap::from([(
            "WORKOS_API_KEY".to_owned(),
            ("frontend".to_owned(), "frontend-key".to_owned()),
        )]);

        let resolved = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::with_divergence(&base, &divergent),
            &tooling_bundle(),
            None,
            None,
        )
        .expect("resolve stack environment");

        assert_eq!(resolved.variables["WORKOS_API_KEY"], "override-wins");
        assert_eq!(resolved.layers["WORKOS_API_KEY"], LAYER_ATTACHMENT);
        assert!(
            resolved.member_overrides.is_empty(),
            "no member may be re-routed onto a bundle copy the override already beat"
        );
        assert_eq!(
            environment_for_member(&resolved, Some("frontend"))["WORKOS_API_KEY"],
            "override-wins",
            "the entitled member reads the override, not the frontend bundle copy"
        );
        // The unused copy is still redacted: it was materialized from the store
        // whether or not anyone is handed it.
        let line =
            crate::app::redact_runtime_log_line(&resolved.redactor, "child printed frontend-key");
        assert_eq!(line, "child printed [REDACTED]");
    }

    /// The env every launch path hands a workload has to be member-resolved.
    /// The local path and the image path build their environments in different
    /// places, so both are pinned here: an image container that read the shared
    /// map directly would silently start with the backend's credential.
    #[test]
    fn every_launch_path_resolves_env_through_the_member() {
        let environment = stack_environment_with(
            BTreeMap::from([
                ("WORKOS_API_KEY".to_owned(), "backend-key".to_owned()),
                ("SHARED_ONLY".to_owned(), "shared".to_owned()),
            ]),
            BTreeMap::from([(
                "frontend".to_owned(),
                BTreeMap::from([("WORKOS_API_KEY".to_owned(), "frontend-key".to_owned())]),
            )]),
        );

        // The helper both paths call.
        let entitled = environment_for_member(&environment, Some("frontend"));
        assert_eq!(entitled["WORKOS_API_KEY"], "frontend-key");
        assert_eq!(entitled["SHARED_ONLY"], "shared");
        for other in [Some("backend"), None] {
            let shared = environment_for_member(&environment, other);
            assert_eq!(
                shared["WORKOS_API_KEY"], "backend-key",
                "a member with no entry keeps the shared copy"
            );
        }

        // The image path, end to end: the container's own environment map.
        let mut config = workspace_config();
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        with_api_image(&mut config, digest);
        // `api` belongs to the backend member; entitle that member instead so
        // the assertion runs against the binding this fixture can build.
        let backend_entitled = stack_environment_with(
            environment.variables.clone(),
            BTreeMap::from([(
                config.bindings["api"].member.clone(),
                BTreeMap::from([("WORKOS_API_KEY".to_owned(), "member-key".to_owned())]),
            )]),
        );
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Image)]),
            env: BTreeMap::new(),
        };
        let mut table = resolve_modes(&config, "feature/image-divergence", &selections, false)
            .expect("resolve image mode");
        pin_image_bindings(&config, &mut table).expect("pin explicit digest");
        let services =
            image_binding_services(&config, &table, &backend_entitled).expect("image services");

        assert_eq!(services.len(), 1);
        assert_eq!(
            services[0].environment["WORKOS_API_KEY"], "member-key",
            "an image container must receive its member's copy, not the shared one"
        );
        assert_eq!(services[0].environment["SHARED_ONLY"], "shared");
    }

    #[test]
    fn migration_against_shared_data_refused_uses_catalog_error() {
        let config = workspace_config();
        let table = resolved_default_table(&config);
        let error = reject_shared_migration(
            &table,
            &[
                "uv".to_owned(),
                "run".to_owned(),
                "alembic".to_owned(),
                "upgrade".to_owned(),
            ],
        )
        .unwrap_err();
        assert_eq!(error.code, "migration_against_shared_data_refused");
        assert_eq!(error.kind, repobox_core::ErrorKind::Conflict);

        reject_shared_migration(
            &table,
            &["uv".to_owned(), "run".to_owned(), "pytest".to_owned()],
        )
        .expect("ordinary command is allowed");
        reject_shared_migration(&table, &["echo".to_owned(), "migrate".to_owned()])
            .expect("a non-command argument named migrate is allowed");
        for command in [
            vec!["npm", "run", "migrate"],
            vec!["bun", "run", "db:migrate"],
            vec!["sh", "-c", "uv run alembic upgrade head"],
            vec!["sh", "-lc", "uv run alembic upgrade head"],
            vec!["env", "sh", "-c", "uv run alembic upgrade head"],
        ] {
            let argv = command.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(
                reject_shared_migration(&table, &argv).unwrap_err().code,
                "migration_against_shared_data_refused"
            );
        }
    }

    #[test]
    fn shared_mode_uses_only_provisioned_readonly_url() {
        let config = workspace_config();
        let table = resolved_default_table(&config);
        let attachments = expand_templates(&table).expect("expand attachments");

        for tooling in [
            BTreeMap::new(),
            BTreeMap::from([("XATA_PREPROD_RO_URL".to_owned(), String::new())]),
        ] {
            let error = resolve_stack_environment(
                &config,
                &table,
                &attachments,
                BaseBundleRef::plain(&BTreeMap::new()),
                &tooling,
                None,
                Some("cached-master"),
            )
            .unwrap_err();
            assert_eq!(error.code, "shared_database_credential_unproven");
        }

        let competing = BTreeMap::from([(
            "DATABASE_URL".to_owned(),
            "postgres://api-bundle-write-role".to_owned(),
        )]);
        let error = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::plain(&competing),
            &tooling_bundle(),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.code, "shared_database_credential_unproven");

        let resolved = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::plain(&BTreeMap::new()),
            &tooling_bundle(),
            None,
            None,
        )
        .expect("proven tooling credential is accepted");
        assert_eq!(
            resolved.variables["DATABASE_URL"],
            tooling_bundle()["XATA_PREPROD_RO_URL"]
        );
        assert!(!resolved.variables.contains_key("XATA_PREPROD_RO_URL"));
        assert!(
            !resolved
                .variables
                .contains_key("REPOBOX_WORKSPACE_MASTER_KEY")
        );

        let mut collision_config = config.clone();
        collision_config
            .state
            .get_mut("redis")
            .expect("redis binding")
            .namespace_env = Some("DATABASE_URL".to_owned());
        let collision_table = resolved_default_table(&collision_config);
        let collision_attachments =
            expand_templates(&collision_table).expect("expand collision attachments");
        let error = resolve_stack_environment(
            &collision_config,
            &collision_table,
            &collision_attachments,
            BaseBundleRef::plain(&BTreeMap::new()),
            &tooling_bundle(),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.code, "shared_database_credential_unproven");
    }

    #[test]
    fn shared_write_escalation_uses_only_proven_app_url() {
        let config = workspace_config();
        let table = resolved_default_table(&config);
        let attachments = expand_templates(&table).expect("expand attachments");
        let app_secret = "postgres://app-role:private-sentinel@xata.invalid/xata";
        let app_bundle = BTreeMap::from([
            ("XATA_PREPROD_APP_URL".to_owned(), app_secret.to_owned()),
            (
                "XATA_ORG_API_KEY".to_owned(),
                "unrelated-tooling".to_owned(),
            ),
            (
                "ALEMBIC_DATABASE_URL".to_owned(),
                "must-never-be-injected".to_owned(),
            ),
        ]);
        let resolved = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::plain(&BTreeMap::new()),
            &tooling_bundle(),
            Some(&app_bundle),
            None,
        )
        .expect("proven app-role credential is accepted");
        assert_eq!(resolved.variables["DATABASE_URL"], app_secret);
        assert!(!resolved.variables.contains_key("XATA_PREPROD_APP_URL"));
        assert!(!resolved.variables.contains_key("ALEMBIC_DATABASE_URL"));
        assert_eq!(
            resolved
                .redactor
                .redact(&format!("failed with {app_secret}")),
            "failed with [REDACTED]"
        );

        for invalid_bundle in [
            BTreeMap::new(),
            BTreeMap::from([("XATA_PREPROD_APP_URL".to_owned(), String::new())]),
            BTreeMap::from([
                ("XATA_PREPROD_APP_URL".to_owned(), app_secret.to_owned()),
                ("DATABASE_URL".to_owned(), "competing".to_owned()),
            ]),
        ] {
            let error = resolve_stack_environment(
                &config,
                &table,
                &attachments,
                BaseBundleRef::plain(&BTreeMap::new()),
                &tooling_bundle(),
                Some(&invalid_bundle),
                None,
            )
            .unwrap_err();
            assert_eq!(error.code, "shared_database_credential_unproven");
        }

        let mut branch_selections = ModeSelections::default();
        branch_selections
            .flags
            .insert("postgres".to_owned(), BindingMode::Branch);
        let branch_table = resolve_modes(&config, "feature/write-mode", &branch_selections, false)
            .expect("resolve branch postgres");
        let error = validate_write_escalation_mode(&branch_table, true).unwrap_err();
        assert_eq!(error.code, "write_escalation_invalid_mode");
        assert_eq!(error.exit_code(), 2);
        assert!(affirmative_response("yes\n"));
        assert!(!affirmative_response("no\n"));
    }

    #[test]
    fn dry_run_plan_omits_secret_values() {
        let context = workspace();
        let config = workspace_config();
        let table = resolved_default_table(&config);
        let attachments = expand_templates(&table).expect("expand attachments");
        let base = BTreeMap::from([(
            "WORKOS_API_KEY".to_owned(),
            "never-serialize-this-secret".to_owned(),
        )]);
        let resolved = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::plain(&base),
            &tooling_bundle(),
            None,
            None,
        )
        .expect("resolve stack environment");
        let plan = stack_plan(
            &context,
            &table,
            "up",
            resolved_environment_assignments(&config, &attachments, &resolved, false),
            None,
        );
        let json = serde_json::to_string(&plan).expect("serialize dry-run plan");
        assert!(json.contains("WORKOS_API_KEY"));
        assert!(!json.contains("never-serialize-this-secret"));
        assert!(!json.contains("top-secret"));
        let serialized = serde_json::to_value(&plan).expect("serialize plan metadata");
        let override_assignment = serialized["environment_variables"]
            .as_array()
            .expect("environment assignment array")
            .iter()
            .find(|assignment| assignment["name"] == "BILLING_PROVIDER")
            .expect("manifest override assignment");
        assert_eq!(override_assignment["source"], "manifest_override");
        assert_eq!(override_assignment["secret"], true);
        assert!(override_assignment.get("value").is_none());

        let planned = planned_stack_environment(&config, &table, &attachments, false)
            .expect("plan stack environment");
        assert!(planned.iter().all(|assignment| !assignment.name.is_empty()));
        assert!(planned.iter().any(|assignment| {
            assignment.name == "REDIS_URL" && assignment.layer == EnvLayer::Attachment
        }));
        assert!(
            !planned
                .iter()
                .any(|assignment| assignment.name == "ALEMBIC_DATABASE_URL")
        );
    }

    #[test]
    fn ordered_backend_assignment_uses_non_secret_path_provenance() {
        let context = workspace();
        let config = workspace_config();
        let table = resolved_default_table(&config);
        let attachments = expand_templates(&table).expect("expand attachments");
        let secret = "ordered-backend-secret";
        let base = BTreeMap::from([("ORDERED_BACKEND_KEY".to_owned(), secret.to_owned())]);
        let sources = BTreeMap::from([(
            "ORDERED_BACKEND_KEY".to_owned(),
            "infisical:/api".to_owned(),
        )]);
        let environment = resolve_stack_environment(
            &config,
            &table,
            &attachments,
            BaseBundleRef::with_sources(&base, &sources, &BTreeMap::new()),
            &tooling_bundle(),
            None,
            None,
        )
        .expect("resolve stack environment");
        let plan = stack_plan(
            &context,
            &table,
            "up",
            resolved_environment_assignments(&config, &attachments, &environment, false),
            None,
        );
        let assignment = plan
            .environment_variables
            .iter()
            .find(|assignment| assignment.name == "ORDERED_BACKEND_KEY")
            .expect("ordered backend assignment");
        assert_eq!(assignment.source, "infisical:/api");
        assert!(assignment.secret);
        assert!(!serde_json::to_string(&plan).unwrap().contains(secret));
    }

    #[test]
    fn generated_config_applies_off_tier_rewrite_outside_member_repositories() {
        let directory = tempdir().expect("generated config tempdir");
        let backend = directory.path().join("workspace/backend");
        let frontend = directory.path().join("workspace/frontend");
        fs::create_dir_all(&frontend).expect("create frontend repository");
        let source = write_source_service_config(&backend);
        let state_root = directory.path().join("xdg-state");
        let state = state_root.join("workspaces/workspace/environment");
        let table = generated_config_table(BindingMode::Off);
        let mut attachments = expand_templates(&table).expect("expand attachment plan");

        let plan = prepare_service_config(
            &table,
            &mut attachments,
            &source,
            &state_root,
            &state,
            false,
        )
        .expect("generate service config");

        assert_eq!(plan.target_path, state.join(SERVICE_CONFIG_OUTPUT_FILE));
        assert_eq!(plan.rewrite_names, vec!["infrastructure.storage.tier"]);
        assert!(!plan.target_path.starts_with(&backend));
        assert!(!plan.target_path.starts_with(&frontend));
        assert_eq!(
            attachments.values.get(SERVICE_CONFIG_ENV),
            Some(&plan.target_path.display().to_string())
        );
        let generated: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            &fs::read_to_string(&plan.target_path).expect("read generated service config"),
        )
        .expect("parse generated service config");
        assert_eq!(
            generated["infrastructure"]["storage"]["tier"].as_str(),
            Some("platform")
        );
        assert_eq!(
            generated["infrastructure"]["storage"]["access_key"].as_str(),
            Some("${S3_ACCESS_KEY}")
        );
        assert_eq!(
            generated["infrastructure"]["database"]["tier"].as_str(),
            Some("customer")
        );
        assert_eq!(generated["logging"]["level"].as_str(), Some("info"));
        assert!(generated.get("storage").is_none());
    }

    #[test]
    fn generated_config_leaves_tier_unchanged_when_blob_is_shared() {
        let directory = tempdir().expect("generated config tempdir");
        let source = write_source_service_config(&directory.path().join("workspace/backend"));
        let state_root = directory.path().join("xdg-state");
        let state = state_root.join("workspaces/workspace/environment");
        let table = generated_config_table(BindingMode::Shared);

        let plan = generate_service_config(&table, &source, &state_root, &state)
            .expect("generate service config without tier rewrite");

        assert!(plan.rewrite_names.is_empty());
        let generated: serde_yaml_ng::Value = serde_yaml_ng::from_str(
            &fs::read_to_string(&plan.target_path).expect("read generated service config"),
        )
        .expect("parse generated service config");
        assert_eq!(
            generated["infrastructure"]["storage"]["tier"].as_str(),
            Some("customer")
        );
        assert_eq!(
            generated["infrastructure"]["database"]["tier"].as_str(),
            Some("customer")
        );
    }

    #[test]
    fn generated_config_dry_run_reports_names_and_writes_nothing() {
        let directory = tempdir().expect("generated config tempdir");
        let repository = directory.path().join("workspace/backend");
        fs::create_dir_all(repository.join(".git")).expect("mark member repository");
        let source = repository.join(SERVICE_CONFIG_SOURCE_FILE);
        let state_root = directory.path().join("xdg-state");
        let state = state_root.join("workspaces/workspace/environment");
        let table = generated_config_table(BindingMode::Off);
        let mut attachments = expand_templates(&table).expect("expand attachment plan");

        let plan =
            prepare_service_config(&table, &mut attachments, &source, &state_root, &state, true)
                .expect("plan generated service config");

        assert_eq!(plan.rewrite_names, vec!["infrastructure.storage.tier"]);
        assert_eq!(plan.target_path, state.join(SERVICE_CONFIG_OUTPUT_FILE));
        assert_eq!(
            attachments.values.get(SERVICE_CONFIG_ENV),
            Some(&plan.target_path.display().to_string())
        );
        assert!(
            !state.exists(),
            "dry-run must not create the state directory"
        );
        assert!(
            !plan.target_path.exists(),
            "dry-run must not write the artifact"
        );
    }

    #[cfg(unix)]
    #[test]
    fn generated_config_output_is_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().expect("generated config tempdir");
        let source = write_source_service_config(&directory.path().join("workspace/backend"));
        let state_root = directory.path().join("xdg-state");
        let state = state_root.join("workspaces/workspace/environment");
        let table = generated_config_table(BindingMode::Off);

        let plan = generate_service_config(&table, &source, &state_root, &state)
            .expect("generate private service config");

        let mode = fs::metadata(plan.target_path)
            .expect("generated config metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn generated_config_refuses_repository_target() {
        let directory = tempdir().expect("generated config tempdir");
        let backend = directory.path().join("workspace/backend");
        let source = write_source_service_config(&backend);
        let table = generated_config_table(BindingMode::Off);

        let error =
            generate_service_config(&table, &source, directory.path(), &backend.join(".repobox"))
                .expect_err("repository target must be refused");

        assert_eq!(error.code, "generated_config_inside_repository");
        assert!(!backend.join(".repobox").exists());
    }

    #[test]
    fn generated_config_refuses_sibling_member_repository_target() {
        let directory = tempdir().expect("generated config tempdir");
        let backend = directory.path().join("workspace/backend");
        let frontend = directory.path().join("workspace/frontend");
        let source = write_source_service_config(&backend);
        fs::create_dir_all(frontend.join(".git")).expect("mark sibling member repository");
        let table = generated_config_table(BindingMode::Off);

        let error = generate_service_config(
            &table,
            &source,
            directory.path(),
            &frontend.join(".repobox"),
        )
        .expect_err("sibling repository target must be refused");

        assert_eq!(error.code, "generated_config_inside_repository");
    }

    #[cfg(unix)]
    #[test]
    fn generated_config_refuses_symlinked_repository_ancestor() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().expect("generated config tempdir");
        let backend = directory.path().join("workspace/backend");
        let source = write_source_service_config(&backend);
        let state_root = directory.path().join("xdg-state");
        fs::create_dir_all(&state_root).expect("create state root");
        let state_link = state_root.join("workspaces");
        symlink(&backend, &state_link).expect("link state target into member repository");
        let table = generated_config_table(BindingMode::Off);

        let error = generate_service_config(
            &table,
            &source,
            &state_root,
            &state_link.join("environment"),
        )
        .expect_err("symlinked repository target must be refused");

        assert_eq!(error.code, "generated_config_inside_repository");
    }

    #[cfg(unix)]
    #[test]
    fn generated_config_refuses_state_ancestor_symlink_escape() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().expect("generated config tempdir");
        let source = write_source_service_config(&directory.path().join("workspace/backend"));
        let state_root = directory.path().join("xdg-state");
        let outside = directory.path().join("outside-state");
        fs::create_dir_all(&state_root).expect("create trusted state root");
        fs::create_dir_all(&outside).expect("create non-repository escape target");
        symlink(&outside, state_root.join("workspaces"))
            .expect("link workspace state outside trusted root");
        let target = state_root.join("workspaces/workspace/environment");
        let table = generated_config_table(BindingMode::Off);

        let dry_run_error = plan_service_config(&table, &source, &state_root, &target)
            .expect_err("dry-run state ancestor symlink escape must be refused");
        let error = generate_service_config(&table, &source, &state_root, &target)
            .expect_err("state ancestor symlink escape must be refused");

        assert_eq!(dry_run_error.code, "generated_config_inside_repository");
        assert_eq!(error.code, "generated_config_inside_repository");
        assert!(!outside.join("workspace/environment").exists());
    }

    #[cfg(unix)]
    #[test]
    fn generated_config_write_rejects_state_root_symlink_swap_before_pin() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().expect("generated config tempdir");
        let backend = directory.path().join("workspace/backend");
        let source = write_source_service_config(&backend);
        let state_root = directory.path().join("xdg-state");
        let target = state_root.join("workspaces/workspace/environment");
        let target_path = target.join(SERVICE_CONFIG_OUTPUT_FILE);
        fs::create_dir_all(&target).expect("create validated target state directory");

        let validated_state_root =
            super::validate_service_config_paths(&source, &state_root, &target_path)
                .expect("validate original state root");
        fs::rename(&state_root, directory.path().join("parked-state"))
            .expect("park validated state root");
        symlink(&backend, &state_root).expect("swap state root to repository symlink");

        let error = super::write_service_config_private(
            &state_root,
            &validated_state_root,
            &target,
            &target_path,
            b"storage:\n  tier: platform\n",
        )
        .expect_err("symlink swapped before pin must be refused");

        assert_eq!(error.code, "service_config_write_failed");
        assert!(!backend.join("workspaces/workspace/environment").exists());
    }

    #[cfg(unix)]
    #[test]
    fn generated_config_write_stays_in_pinned_directory_during_ancestor_swap() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().expect("generated config tempdir");
        let state_root = directory.path().join("xdg-state");
        let workspaces = state_root.join("workspaces");
        let target = workspaces.join("workspace/environment");
        fs::create_dir_all(&target).expect("create target state directory");
        let target_path = target.join(SERVICE_CONFIG_OUTPUT_FILE);
        let parked = state_root.join("pinned-workspaces");
        let outside = directory.path().join("outside-state");
        fs::create_dir_all(&outside).expect("create swap destination");
        let validated_state_root =
            fs::canonicalize(&state_root).expect("resolve validated state root");

        super::write_service_config_private_unix(
            &state_root,
            &validated_state_root,
            &target,
            &target_path,
            b"storage:\n  tier: platform\n",
            || {
                fs::rename(&workspaces, &parked).expect("move pinned ancestor");
                symlink(&outside, &workspaces).expect("swap lexical ancestor to symlink");
            },
        )
        .expect("write through pinned target directory");

        let pinned_target = parked.join("workspace/environment");
        assert_eq!(
            fs::read_to_string(pinned_target.join(SERVICE_CONFIG_OUTPUT_FILE))
                .expect("read atomically renamed output"),
            "storage:\n  tier: platform\n"
        );
        assert!(!outside.join("workspace/environment").exists());
        assert!(
            fs::read_dir(&pinned_target)
                .expect("read pinned target")
                .all(|entry| !entry
                    .expect("read target entry")
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")),
            "successful atomic rename must leave no temporary file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn generated_config_concurrent_writes_remain_atomic_and_private() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Barrier};

        let directory = tempdir().expect("generated config tempdir");
        let state_root = directory.path().join("xdg-state");
        let target = state_root.join("workspaces/workspace/environment");
        let target_path = target.join(SERVICE_CONFIG_OUTPUT_FILE);
        let validated_state_root =
            super::resolve_with_existing_ancestor(&state_root).expect("resolve state root");
        let barrier = Arc::new(Barrier::new(8));
        let mut writers = Vec::new();
        for writer in 0..8 {
            let barrier = Arc::clone(&barrier);
            let state_root = state_root.clone();
            let validated_state_root = validated_state_root.clone();
            let target = target.clone();
            let target_path = target_path.clone();
            writers.push(std::thread::spawn(move || {
                let contents = format!("storage:\n  writer: {writer}\n");
                barrier.wait();
                super::write_service_config_private(
                    &state_root,
                    &validated_state_root,
                    &target,
                    &target_path,
                    contents.as_bytes(),
                )
                .expect("concurrent atomic write");
            }));
        }
        for writer in writers {
            writer.join().expect("writer thread");
        }

        let contents = fs::read_to_string(&target_path).expect("read final config");
        assert!(
            (0..8).any(|writer| contents == format!("storage:\n  writer: {writer}\n")),
            "final config must be one complete writer result"
        );
        assert_eq!(
            fs::metadata(&target_path)
                .expect("generated config metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(
            fs::read_dir(&target)
                .expect("read target")
                .all(|entry| !entry
                    .expect("read target entry")
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")),
            "concurrent writes must leave no temporary files"
        );
    }

    #[test]
    fn generated_config_refuses_relative_target() {
        let directory = tempdir().expect("generated config tempdir");
        let source = write_source_service_config(&directory.path().join("workspace/backend"));
        let table = generated_config_table(BindingMode::Off);

        let error = generate_service_config(
            &table,
            &source,
            directory.path(),
            Path::new("relative-state"),
        )
        .expect_err("relative target must be refused");

        assert_eq!(error.code, "generated_config_inside_repository");
    }

    #[test]
    fn generated_config_rejects_non_mapping_yaml_without_rewrites() {
        for invalid_yaml in ["scalar\n", "- sequence\n"] {
            let directory = tempdir().expect("generated config tempdir");
            let backend = directory.path().join("workspace/backend");
            let source = write_source_service_config(&backend);
            fs::write(&source, invalid_yaml).expect("replace source config");
            let state_root = directory.path().join("xdg-state");
            let state = state_root.join("environment");
            let table = generated_config_table(BindingMode::Shared);

            let error = generate_service_config(&table, &source, &state_root, &state)
                .expect_err("non-mapping YAML root must be refused");

            assert_eq!(error.code, "service_config_invalid");
            assert!(!state.exists());
        }
    }

    #[test]
    fn generated_config_refuses_non_mapping_rewrite_ancestor() {
        let directory = tempdir().expect("generated config tempdir");
        let backend = directory.path().join("workspace/backend");
        let source = write_source_service_config(&backend);
        fs::write(
            &source,
            "infrastructure: not-a-mapping\nlogging:\n  level: info\n",
        )
        .expect("replace source config");
        let state_root = directory.path().join("xdg-state");
        let state = state_root.join("environment");
        let table = generated_config_table(BindingMode::Off);

        let error = generate_service_config(&table, &source, &state_root, &state)
            .expect_err("non-mapping rewrite ancestor must be refused");

        assert_eq!(error.code, "service_config_rewrite_invalid");
        assert!(!state.join(SERVICE_CONFIG_OUTPUT_FILE).exists());
    }

    #[test]
    fn generated_config_env_rejects_build_arg_only_collision() {
        let table = generated_config_table(BindingMode::Shared);
        let mut attachments = expand_templates(&table).expect("expand attachment plan");
        attachments
            .build_arg_names
            .insert(SERVICE_CONFIG_ENV.to_owned());
        let directory = tempdir().expect("generated config tempdir");

        let error = super::insert_service_config_path(
            &mut attachments,
            &directory.path().join(SERVICE_CONFIG_OUTPUT_FILE),
        )
        .expect_err("build argument collision must be refused");

        assert_catalog_error(error, StackErrorCode::WorkspaceManifestInvalid);
    }

    #[test]
    fn generated_config_collision_fails_before_writing_artifact() {
        let directory = tempdir().expect("generated config tempdir");
        let source = write_source_service_config(&directory.path().join("workspace/backend"));
        let state_root = directory.path().join("xdg-state");
        let target = state_root.join("workspaces/workspace/environment");
        let table = generated_config_table(BindingMode::Off);
        let mut attachments = expand_templates(&table).expect("expand attachment plan");
        attachments
            .build_arg_names
            .insert(SERVICE_CONFIG_ENV.to_owned());

        let error = prepare_service_config(
            &table,
            &mut attachments,
            &source,
            &state_root,
            &target,
            false,
        )
        .expect_err("attachment collision must fail before generating config");

        assert_catalog_error(error, StackErrorCode::WorkspaceManifestInvalid);
        assert!(!target.exists());
    }

    fn workspace_yaml_without_state(name: &str) -> String {
        let mut manifest: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(WORKSPACE_FIXTURE).expect("parse workspace fixture as YAML");
        let state = manifest
            .as_mapping_mut()
            .expect("workspace fixture root mapping")
            .get_mut(serde_yaml_ng::Value::String("state".to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping_mut)
            .expect("workspace fixture state mapping");
        assert!(
            state
                .remove(serde_yaml_ng::Value::String(name.to_owned()))
                .is_some(),
            "workspace fixture must declare state binding {name}"
        );
        serde_yaml_ng::to_string(&manifest).expect("serialize modified workspace fixture")
    }

    fn workspace_yaml_with_binding_consume(binding: &str, consumed: &str) -> String {
        let mut manifest: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(WORKSPACE_FIXTURE).expect("parse workspace fixture as YAML");
        let bindings = manifest
            .as_mapping_mut()
            .expect("workspace fixture root mapping")
            .get_mut(serde_yaml_ng::Value::String("bindings".to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping_mut)
            .expect("workspace fixture bindings mapping");
        let binding = bindings
            .get_mut(serde_yaml_ng::Value::String(binding.to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping_mut)
            .unwrap_or_else(|| panic!("workspace fixture must declare code binding {binding}"));
        binding.insert(
            serde_yaml_ng::Value::String("consumes".to_owned()),
            serde_yaml_ng::Value::Sequence(vec![serde_yaml_ng::Value::String(consumed.to_owned())]),
        );
        serde_yaml_ng::to_string(&manifest).expect("serialize modified workspace fixture")
    }

    fn workspace_yaml_without_state_local(name: &str) -> String {
        let mut manifest: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(WORKSPACE_FIXTURE).expect("parse workspace fixture as YAML");
        let state = manifest
            .as_mapping_mut()
            .expect("workspace fixture root mapping")
            .get_mut(serde_yaml_ng::Value::String("state".to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping_mut)
            .expect("workspace fixture state mapping");
        let target = state
            .get_mut(serde_yaml_ng::Value::String(name.to_owned()))
            .and_then(serde_yaml_ng::Value::as_mapping_mut)
            .unwrap_or_else(|| panic!("workspace fixture must declare state binding {name}"));
        assert!(
            target
                .remove(serde_yaml_ng::Value::String("local".to_owned()))
                .is_some(),
            "workspace fixture state binding {name} must declare local"
        );
        if name == "redis" {
            target.insert(
                serde_yaml_ng::Value::String("default_mode".to_owned()),
                serde_yaml_ng::Value::String("shared".to_owned()),
            );
        }
        serde_yaml_ng::to_string(&manifest).expect("serialize modified workspace fixture")
    }

    fn binding<'a>(table: &'a BindingTable, name: &str) -> &'a ResolvedBinding {
        table
            .bindings
            .iter()
            .find(|binding| binding.wire.name == name)
            .unwrap_or_else(|| panic!("missing binding {name}"))
    }

    #[test]
    fn workspace_context_loads_from_nested_directory() {
        let _context = workspace();
    }

    #[test]
    fn workspace_context_reports_catalog_error_when_manifest_is_missing() {
        let directory = tempdir().expect("empty tempdir");
        let error = WorkspaceContext::load(directory.path()).expect_err("manifest is required");

        assert_eq!(error.code, StackErrorCode::WorkspaceManifestNotFound.code());
        assert_eq!(error.kind, StackErrorCode::WorkspaceManifestNotFound.kind());
        assert_eq!(
            error.suggestion.as_deref(),
            Some(StackErrorCode::WorkspaceManifestNotFound.suggestion())
        );
    }

    #[test]
    fn workspace_context_reports_catalog_error_when_manifest_is_invalid() {
        let directory = tempdir().expect("workspace tempdir");
        let manifest = directory.path().join("repobox.workspace.yml");
        fs::write(&manifest, "version: definitely-not-a-number\n")
            .expect("write invalid workspace manifest");

        let error = WorkspaceContext::load(directory.path()).expect_err("manifest is invalid");

        assert_catalog_error(error, StackErrorCode::WorkspaceManifestInvalid);
    }

    #[test]
    fn explicit_flags_reject_unknown_binding() {
        let context = workspace();
        let mut args = args();
        args.local.push("missing".to_owned());

        let error = validate_explicit_mode_flags(&context.config, &args).unwrap_err();
        assert_catalog_error(error, StackErrorCode::UnknownBinding);
    }

    #[test]
    fn explicit_flags_reject_conflicting_modes() {
        let context = workspace();
        let mut args = args();
        args.local.push("api".to_owned());
        args.shared.push("api".to_owned());

        let error = validate_explicit_mode_flags(&context.config, &args).unwrap_err();
        assert_catalog_error(error, StackErrorCode::ConflictingModeFlags);
    }

    #[test]
    fn explicit_flags_allow_duplicate_selection_in_one_mode() {
        let context = workspace();
        let mut args = args();
        args.local = vec!["api".to_owned(), "api".to_owned()];

        validate_explicit_mode_flags(&context.config, &args).expect("same mode is not a conflict");
    }

    #[test]
    fn explicit_flags_reject_branch_for_code_binding() {
        let context = workspace();
        let mut args = args();
        args.branch.push("api".to_owned());

        let error = validate_explicit_mode_flags(&context.config, &args).unwrap_err();
        assert_catalog_error(error, StackErrorCode::IllegalModeForKind);
    }

    #[test]
    fn explicit_flags_reject_hosted_for_state_binding() {
        let context = workspace();
        let mut args = args();
        args.hosted.push("postgres".to_owned());

        let error = validate_explicit_mode_flags(&context.config, &args).unwrap_err();
        assert_catalog_error(error, StackErrorCode::IllegalModeForKind);
    }

    #[test]
    fn explicit_flags_allow_every_legal_kind_mode() {
        let context = workspace();
        let mut args = args();
        args.shared.push("api".to_owned());
        args.local.push("worker".to_owned());
        args.hosted.push("web".to_owned());
        args.branch.push("postgres".to_owned());
        args.local.push("redis".to_owned());
        args.off.push("blob".to_owned());

        validate_explicit_mode_flags(&context.config, &args).expect("legal modes validate");
    }

    #[test]
    fn hosted_modal_alone_is_accepted_and_reports_its_deprecation() {
        let context = workspace();
        let mut args = args();
        args.hosted = vec!["modal".to_owned(), "modal".to_owned()];
        args.local.push("postgres".to_owned());
        let selection =
            take_hosted_runtime(&context.config, &mut args, &quiet_output()).expect("hosted modal");
        assert_eq!(selection, Some(RuntimeSelector::Modal));
        assert!(args.hosted.is_empty());
        validate_explicit_mode_flags(&context.config, &args).expect("remaining flags validate");
    }

    /// The canonical spelling behaves identically and raises no deprecation.
    #[test]
    fn runtime_modal_is_accepted_without_a_deprecation() {
        let context = workspace();
        let mut args = args();
        args.runtime = Some(RuntimeSelector::Modal);
        args.local.push("postgres".to_owned());
        let selection = take_hosted_runtime(&context.config, &mut args, &quiet_output())
            .expect("runtime modal");
        assert_eq!(selection, Some(RuntimeSelector::Modal));
    }

    /// Precedence is argv then manifest then local — and `--runtime local`
    /// must be able to override a cloud manifest default without editing it.
    #[test]
    fn the_manifest_default_is_used_only_when_argv_names_no_runtime() {
        let mut context = workspace();
        context.config.runtime = Some(WorkspaceRuntimeConfig {
            default: RuntimeSelector::Modal,
        });
        let mut args = args();
        args.local.push("postgres".to_owned());
        let from_manifest =
            take_hosted_runtime(&context.config, &mut args, &quiet_output()).expect("manifest");
        assert_eq!(from_manifest, Some(RuntimeSelector::Modal));

        let mut explicit_local = args;
        explicit_local.runtime = Some(RuntimeSelector::Local);
        let overridden = take_hosted_runtime(&context.config, &mut explicit_local, &quiet_output())
            .expect("argv wins");
        assert_eq!(overridden, None);
    }

    /// Two runtimes named in one argv is never resolved by precedence: a
    /// silent winner here launches the wrong cloud.
    #[test]
    fn a_runtime_that_disagrees_with_the_alias_fails_closed() {
        let context = workspace();
        let mut args = args();
        args.runtime = Some(RuntimeSelector::Daytona);
        args.hosted.push("modal".to_owned());
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedRuntimeConflict);
    }

    /// Both cloud runtimes have a driver, so neither is refused as unknown —
    /// and the list a refusal reads from is the list the dispatch uses, so the
    /// grammar and the driver set cannot disagree.
    #[test]
    fn every_cloud_runtime_token_has_a_driver_in_this_build() {
        for selector in [RuntimeSelector::Modal, RuntimeSelector::Daytona] {
            assert!(
                super::HOSTED_RUNTIME_DRIVERS.contains(&selector.as_str()),
                "{} parses as a runtime but has no driver",
                selector.as_str()
            );
        }
    }

    /// `--runtime daytona` with no credential refuses by name and before any
    /// network call. An SDK 401 traceback names neither the variable nor the
    /// action, and `--dry-run` must refuse on the same terms rather than
    /// previewing a plan it would fail to execute.
    #[test]
    fn runtime_daytona_without_a_credential_refuses_by_name() {
        if std::env::var("DAYTONA_API_KEY").is_ok_and(|value| !value.trim().is_empty()) {
            // The check reads the process environment, which this test may not
            // mutate under `edition 2024`. A machine that has the credential
            // exercises the launch path instead.
            return;
        }
        let context = workspace();
        let mut args = args();
        args.runtime = Some(RuntimeSelector::Daytona);
        args.local.push("postgres".to_owned());
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert!(
            error.message.contains("DAYTONA_API_KEY"),
            "the refusal must name the variable to export: {}",
            error.message
        );
        assert_catalog_error(error, StackErrorCode::DaytonaApiKeyMissing);
    }

    /// A binding named after *either* cloud runtime collides with it.
    #[test]
    fn runtime_daytona_collides_with_a_binding_named_daytona() {
        let mut context = workspace();
        let api = context.config.bindings.get("api").expect("api").clone();
        context.config.bindings.insert("daytona".to_owned(), api);
        let mut args = args();
        args.runtime = Some(RuntimeSelector::Daytona);
        args.local.push("postgres".to_owned());
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedRuntimeNameCollidesWithBinding);
    }

    #[test]
    fn hosted_binding_without_runtime_fails_closed() {
        let context = workspace();
        let mut args = args();
        args.hosted.push("api".to_owned());
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedRuntimeRequired);
    }

    #[test]
    fn hosted_modal_mixed_with_bindings_fails_closed() {
        let context = workspace();
        let mut args = args();
        args.hosted = vec!["modal".to_owned(), "api".to_owned()];
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedRuntimeMixedWithBindings);
    }

    #[test]
    fn hosted_modal_collides_with_binding_named_modal() {
        let mut context = workspace();
        let api = context.config.bindings.get("api").expect("api").clone();
        context.config.bindings.insert("modal".to_owned(), api);
        let mut args = args();
        args.hosted.push("modal".to_owned());
        args.local.push("postgres".to_owned());
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedRuntimeNameCollidesWithBinding);
    }

    #[test]
    fn hosted_modal_refuses_share() {
        let context = workspace();
        let mut args = args();
        args.hosted.push("modal".to_owned());
        args.local.push("postgres".to_owned());
        args.share = Some(ShareMode::Tailscale);
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedShareUnsupported);
    }

    #[test]
    fn hosted_modal_refuses_implicit_shared_postgres() {
        let context = workspace();
        let mut args = args();
        args.hosted.push("modal".to_owned());
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedSharedPostgresRefused);
    }

    #[test]
    fn hosted_modal_refuses_explicit_shared_postgres() {
        let context = workspace();
        let mut args = args();
        args.hosted.push("modal".to_owned());
        args.shared.push("postgres".to_owned());
        let error = take_hosted_runtime(&context.config, &mut args, &quiet_output()).unwrap_err();
        assert_catalog_error(error, StackErrorCode::HostedSharedPostgresRefused);
    }

    #[test]
    fn hosted_modal_dry_run_plan_names_sandbox_runtime() {
        let context = workspace();
        let mut args = args();
        args.hosted.push("modal".to_owned());
        args.local.push("postgres".to_owned());
        let hosted_runtime =
            take_hosted_runtime(&context.config, &mut args, &quiet_output()).expect("hosted modal");
        validate_explicit_mode_flags(&context.config, &args).expect("flags");
        let flags = explicit_mode_selections(&args).expect("selections");
        let table = resolve_modes_with_hosted_runtime(
            &context.config,
            "feature/modal",
            &ModeSelections {
                flags,
                env: BTreeMap::new(),
            },
            false,
            hosted_runtime,
        )
        .expect("resolve hosted modal");
        let plan = stack_plan(&context, &table, "up", Vec::new(), None);
        let runtime = plan.runtime.as_ref().expect("hosted plan runtime");
        assert_eq!(runtime.driver, "modal");
        assert_eq!(runtime.location, "sandbox");
        assert_eq!(runtime.sandbox_id, None);
        assert_eq!(runtime.sandbox_name, None);
        assert_eq!(runtime.gateway_url, None);
        assert_eq!(runtime.minio_url, None);
        let json = serde_json::to_value(&plan).expect("serialize plan");
        assert_eq!(json["runtime"]["driver"], "modal");
        assert_eq!(json["runtime"]["location"], "sandbox");
        for key in ["sandbox_id", "sandbox_name", "gateway_url", "minio_url"] {
            assert!(
                json["runtime"][key].is_null(),
                "{key} must serialize as null"
            );
        }
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.code == "hosted_modal_forces_local_code")
        );
        for binding in &plan.bindings {
            if binding.kind == BindingKind::Code && binding.mode != BindingMode::Off {
                assert_eq!(binding.mode, BindingMode::Local);
                assert_eq!(binding.mode_source, ModeSource::Guard);
                assert_eq!(
                    binding.guard.as_ref().map(|guard| guard.code),
                    Some(GuardCode::HostedModalForcesLocalCode)
                );
            }
        }
        let status = stack_status_from_table(&table, &BTreeMap::new());
        assert_eq!(
            status
                .runtime
                .as_ref()
                .map(|runtime| runtime.driver.as_str()),
            Some("modal")
        );
    }

    #[test]
    fn environment_variables_are_separate_mode_inputs() {
        let mut args = args();
        args.shared.push("api".to_owned());

        let flags = explicit_mode_selections(&args).expect("explicit selections");
        let env = environment_mode_selections(Some("web, worker"), Some("postgres"), None)
            .expect("environment selections");

        assert_eq!(
            flags,
            BTreeMap::from([("api".to_owned(), BindingMode::Shared)])
        );
        assert_eq!(
            env,
            BTreeMap::from([
                ("postgres".to_owned(), BindingMode::Branch),
                ("web".to_owned(), BindingMode::Local),
                ("worker".to_owned(), BindingMode::Local),
            ])
        );
    }

    #[test]
    fn flag_beats_environment_variable() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Shared)]),
            env: BTreeMap::from([("api".to_owned(), BindingMode::Local)]),
        };

        let table = resolve_modes(&config, "feature/mode-precedence", &selections, false)
            .expect("resolve modes");
        let api = binding(&table, "api");

        assert_eq!(api.wire.mode, BindingMode::Shared);
        assert_eq!(api.wire.mode_source, ModeSource::Flag);
        assert_eq!(
            api.wire.url.as_deref(),
            Some("https://api.preprod.abhirupghosh.com")
        );
    }

    #[test]
    fn resolve_modes_preserves_manifest_defaults_and_mode_sources() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::from([("postgres".to_owned(), BindingMode::Branch)]),
            env: BTreeMap::from([("web".to_owned(), BindingMode::Local)]),
        };

        let table =
            resolve_modes(&config, "feature/resolver", &selections, false).expect("resolve modes");

        assert_eq!(table.workspace, "platform");
        assert_eq!(table.environment, "feature/resolver");
        assert!(table.isolation.namespace.starts_with("rbx-0a6d2cb9-"));
        assert!(table.isolation.namespace_env.is_empty());

        let web = binding(&table, "web");
        assert_eq!(web.wire.mode, BindingMode::Local);
        assert_eq!(web.wire.mode_source, ModeSource::Env);
        assert_eq!(web.wire.url.as_deref(), Some("http://127.0.0.1:3517"));

        let postgres = binding(&table, "postgres");
        assert_eq!(postgres.wire.mode, BindingMode::Branch);
        assert_eq!(postgres.wire.mode_source, ModeSource::Flag);

        let redis = binding(&table, "redis");
        assert_eq!(redis.wire.mode, BindingMode::Local);
        assert_eq!(redis.wire.mode_source, ModeSource::Manifest);
        assert_eq!(
            redis.wire.namespace.as_deref(),
            Some(table.isolation.namespace.as_str())
        );

        let api = binding(&table, "api");
        assert_eq!(api.wire.mode, BindingMode::Shared);
        assert_eq!(api.wire.mode_source, ModeSource::Manifest);
    }

    #[test]
    fn resolve_modes_retains_only_committed_attachment_descriptors() {
        let config = workspace_config();
        let table = resolve_modes(
            &config,
            "feature/metadata",
            &ModeSelections::default(),
            false,
        )
        .expect("resolve modes");

        let web = binding(&table, "web");
        assert_eq!(web.consumes, vec!["api"]);
        assert_eq!(
            web.publish_templates
                .get("NEURA_APP_BASE_URL")
                .map(String::as_str),
            Some("{url}")
        );
        assert_eq!(
            web.build_arg_names,
            BTreeSet::from([
                "NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED".to_owned(),
                "NEXT_PUBLIC_WORKOS_REDIRECT_URI".to_owned(),
                "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned(),
            ])
        );
        match web
            .attachment_env
            .get("NEXT_SERVER_ACTIONS_ENCRYPTION_KEY")
            .expect("generated descriptor")
        {
            AttachmentConfig::Code(config) => {
                let generated = config.generated.as_ref().expect("generated config");
                assert!(generated.stable_per_environment);
                assert_eq!(generated.bytes, 32);
                assert!(config.value.is_none());
            }
            AttachmentConfig::State(_) => panic!("web env must be a code descriptor"),
        }

        let postgres = binding(&table, "postgres");
        match postgres
            .attachment_env
            .get("ALEMBIC_DATABASE_URL")
            .expect("state descriptor")
        {
            AttachmentConfig::State(StateEnvBinding::Detailed(config)) => {
                assert!(config.direct);
                assert!(config.refuse_when_shared);
            }
            _ => panic!("alembic env must retain its detailed state descriptor"),
        }
    }

    #[test]
    fn template_expansion_table_cases() {
        struct Case {
            name: &'static str,
            flags: &'static [(&'static str, BindingMode)],
            api_url: &'static str,
            web_url: &'static str,
        }

        let cases = [
            Case {
                name: "local-web",
                flags: &[("web", BindingMode::Local)],
                api_url: "https://api.preprod.abhirupghosh.com",
                web_url: "http://127.0.0.1:3517",
            },
            Case {
                name: "local-api-worker-branch-postgres",
                flags: &[
                    ("api", BindingMode::Local),
                    ("worker", BindingMode::Local),
                    ("postgres", BindingMode::Branch),
                ],
                api_url: "http://127.0.0.1:8000",
                web_url: "https://app.preprod.abhirupghosh.com",
            },
            Case {
                name: "local-web-api",
                flags: &[("web", BindingMode::Local), ("api", BindingMode::Local)],
                api_url: "http://127.0.0.1:8000",
                web_url: "http://127.0.0.1:3517",
            },
        ];

        for case in cases {
            let mut config = workspace_config();
            let web_env = &mut config.bindings.get_mut("web").expect("web binding").env;
            web_env.insert(
                "API_REFERENCE".to_owned(),
                EnvValueConfig {
                    value: Some("{api.url}/v1".to_owned()),
                    generated: None,
                    build_arg: false,
                },
            );
            web_env.insert(
                "WORKSPACE_NAMESPACE".to_owned(),
                EnvValueConfig {
                    value: Some("{namespace}".to_owned()),
                    generated: None,
                    build_arg: false,
                },
            );
            let selections = ModeSelections {
                flags: case
                    .flags
                    .iter()
                    .map(|(name, mode)| ((*name).to_owned(), *mode))
                    .collect(),
                env: BTreeMap::new(),
            };
            let environment = format!("feature/{}", case.name);
            let table = resolve_modes(&config, &environment, &selections, false)
                .unwrap_or_else(|error| panic!("{} did not resolve: {error}", case.name));
            let plan = expand_templates(&table)
                .unwrap_or_else(|error| panic!("{} did not expand: {error}", case.name));

            assert_eq!(
                plan.values,
                BTreeMap::from([("NODE_ENV".to_owned(), "development".to_owned())]),
                "{} literal values",
                case.name
            );
            assert_eq!(
                plan.templates,
                BTreeMap::from([
                    ("API_REFERENCE".to_owned(), format!("{}/v1", case.api_url),),
                    ("PEPPER_API_URL".to_owned(), case.api_url.to_owned()),
                    ("NEURA_API_BASE_URL".to_owned(), case.api_url.to_owned(),),
                    ("NEURA_APP_BASE_URL".to_owned(), case.web_url.to_owned(),),
                    (
                        "NEXT_PUBLIC_WORKOS_REDIRECT_URI".to_owned(),
                        format!("{}/auth/workos/callback", case.web_url),
                    ),
                    (
                        "WORKSPACE_NAMESPACE".to_owned(),
                        table.isolation.namespace.clone(),
                    ),
                ]),
                "{} expanded templates",
                case.name
            );
            assert_eq!(
                plan.build_arg_names,
                BTreeSet::from([
                    "NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED".to_owned(),
                    "NEXT_PUBLIC_WORKOS_REDIRECT_URI".to_owned(),
                    "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned(),
                ]),
                "{} build args",
                case.name
            );
            assert_eq!(
                plan.generated.keys().cloned().collect::<BTreeSet<_>>(),
                BTreeSet::from(["NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned()]),
                "{} generated descriptors",
                case.name
            );
        }
    }

    #[test]
    fn unknown_template_reference_is_usage_error() {
        let cases = [
            "{missing.url}",
            "{missing}",
            "{url",
            "{{url}}",
            "{url}}",
            "{api..url}",
            "{.url}",
            "{api/url}",
            "{api url}",
        ];

        for template in cases {
            let mut config = workspace_config();
            config
                .bindings
                .get_mut("web")
                .expect("web binding")
                .env
                .get_mut("NODE_ENV")
                .expect("NODE_ENV descriptor")
                .value = Some(template.to_owned());
            let table = resolve_modes(
                &config,
                "feature/unknown-template",
                &ModeSelections::default(),
                false,
            )
            .expect("fixture resolves");

            let error = expand_templates(&table).expect_err("unknown template must fail");
            assert_catalog_error(error.clone(), StackErrorCode::UnknownTemplateReference);
            assert!(error.message.contains("NODE_ENV"));
            assert!(error.message.contains(template));
        }
    }

    #[test]
    fn literal_braces_are_preserved() {
        let cases = [
            r#"{"key":"value"}"#,
            r#"{"nested":{"template":"{missing}"}}"#,
            r#"data={"nested":{"template":"{missing}"}}"#,
            r"item-[0-9]{2,4}",
            "${HOME}/bin",
        ];

        for value in cases {
            let mut config = workspace_config();
            config
                .bindings
                .get_mut("web")
                .expect("web binding")
                .env
                .get_mut("NODE_ENV")
                .expect("NODE_ENV descriptor")
                .value = Some(value.to_owned());
            let table = resolve_modes(
                &config,
                "feature/literal-braces",
                &ModeSelections::default(),
                false,
            )
            .expect("fixture resolves");

            let plan = expand_templates(&table).expect("literal braces must remain valid");
            assert_eq!(plan.values.get("NODE_ENV").map(String::as_str), Some(value));
        }
    }

    #[test]
    fn binding_cycle_detected() {
        let yaml = workspace_yaml_with_binding_consume("api", "web");
        let config = WorkspaceConfig::from_yaml(&yaml).expect("cycle is otherwise valid YAML");
        let error = resolve_modes(
            &config,
            "feature/consumes-cycle",
            &ModeSelections::default(),
            false,
        )
        .expect_err("api -> web -> api must fail before expansion");
        assert_catalog_error(error.clone(), StackErrorCode::BindingCycleDetected);
        assert!(error.message.contains("api -> web -> api"));
    }

    #[test]
    fn inactive_bindings_still_reject_invalid_topology() {
        let yaml = workspace_yaml_with_binding_consume("api", "web");
        let config = WorkspaceConfig::from_yaml(&yaml).expect("cycle is otherwise valid YAML");
        let error = resolve_modes(
            &config,
            "feature/inactive-consumes-cycle",
            &ModeSelections {
                flags: BTreeMap::from([
                    ("api".to_owned(), BindingMode::Off),
                    ("web".to_owned(), BindingMode::Off),
                ]),
                env: BTreeMap::new(),
            },
            false,
        )
        .expect_err("invalid topology is rejected before mode-dependent work");
        assert_catalog_error(error, StackErrorCode::BindingCycleDetected);
    }

    #[test]
    fn cross_binding_template_requires_declared_consume() {
        let mut config = workspace_config();
        let web = config.bindings.get_mut("web").expect("web binding");
        web.consumes.clear();
        web.env.insert(
            "API_REFERENCE".to_owned(),
            EnvValueConfig {
                value: Some("{api.url}/v1".to_owned()),
                generated: None,
                build_arg: false,
            },
        );
        let table = resolve_modes(
            &config,
            "feature/undeclared-template-reference",
            &ModeSelections::default(),
            false,
        )
        .expect("modes resolve before expansion");

        let error = expand_templates(&table).expect_err("undeclared reference must fail");
        assert_catalog_error(error, StackErrorCode::UnknownTemplateReference);
    }

    #[test]
    fn template_expansion_rejects_key_collisions() {
        let mut config = workspace_config();
        config
            .bindings
            .get_mut("web")
            .expect("web binding")
            .env
            .insert(
                "PEPPER_API_URL".to_owned(),
                EnvValueConfig {
                    value: Some("literal collision".to_owned()),
                    generated: None,
                    build_arg: false,
                },
            );
        let table = resolve_modes(
            &config,
            "feature/attachment-collision",
            &ModeSelections::default(),
            false,
        )
        .expect("fixture resolves");

        let error = expand_templates(&table).expect_err("collision must be rejected");
        assert_catalog_error(error, StackErrorCode::WorkspaceManifestInvalid);
    }

    #[test]
    fn committed_workspace_fixture_produces_attachment_plan() {
        let config = workspace_config();
        let table = resolve_modes(
            &config,
            "feature/committed-fixture",
            &ModeSelections::default(),
            false,
        )
        .expect("resolve committed fixture");
        let plan = expand_templates(&table).expect("expand committed fixture");

        assert_eq!(
            plan.values,
            BTreeMap::from([("NODE_ENV".to_owned(), "development".to_owned())])
        );
        assert_eq!(
            plan.templates,
            BTreeMap::from([
                (
                    "NEXT_PUBLIC_WORKOS_REDIRECT_URI".to_owned(),
                    "https://app.preprod.abhirupghosh.com/auth/workos/callback".to_owned(),
                ),
                (
                    "PEPPER_API_URL".to_owned(),
                    "https://api.preprod.abhirupghosh.com".to_owned(),
                ),
                (
                    "NEURA_API_BASE_URL".to_owned(),
                    "https://api.preprod.abhirupghosh.com".to_owned(),
                ),
                (
                    "NEURA_APP_BASE_URL".to_owned(),
                    "https://app.preprod.abhirupghosh.com".to_owned(),
                ),
            ])
        );
        assert_eq!(
            plan.build_arg_names,
            BTreeSet::from([
                "NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED".to_owned(),
                "NEXT_PUBLIC_WORKOS_REDIRECT_URI".to_owned(),
                "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned(),
            ])
        );
        assert_eq!(
            plan.generated,
            BTreeMap::from([(
                "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned(),
                GeneratedSecretConfig {
                    stable_per_environment: true,
                    bytes: 32,
                },
            )])
        );

        let source = include_str!("stack.rs");
        for declaration in [
            "pub(crate) struct BindingTable",
            "pub(crate) struct ResolvedBinding",
            "pub(crate) struct AttachmentPlan",
        ] {
            let declaration_offset = source.find(declaration).expect("resolver declaration");
            let derive_offset = source[..declaration_offset]
                .rfind("#[derive(")
                .expect("resolver derive");
            let derive_end = source[derive_offset..]
                .find(")]")
                .map(|offset| derive_offset + offset + 2)
                .expect("complete derive");
            let derive = &source[derive_offset..derive_end];
            assert!(
                !derive.contains("Serialize"),
                "{declaration} is serializable"
            );
            assert!(!derive.contains("JsonSchema"), "{declaration} has a schema");
        }
    }

    #[test]
    fn resolve_modes_rejects_unknown_binding_with_catalog_error() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::new(),
            env: BTreeMap::from([("missing".to_owned(), BindingMode::Local)]),
        };

        let error = resolve_modes(&config, "feature/unknown", &selections, false).unwrap_err();
        assert_catalog_error(error, StackErrorCode::UnknownBinding);
    }

    #[test]
    fn resolve_modes_rejects_illegal_code_mode_with_catalog_error() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Branch)]),
            env: BTreeMap::new(),
        };

        let error = resolve_modes(&config, "feature/illegal", &selections, false).unwrap_err();
        assert_catalog_error(error, StackErrorCode::IllegalModeForKind);
    }

    #[test]
    fn resolve_modes_rejects_illegal_state_mode_with_catalog_error() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::from([("postgres".to_owned(), BindingMode::Hosted)]),
            env: BTreeMap::new(),
        };

        let error = resolve_modes(&config, "feature/illegal", &selections, false).unwrap_err();
        assert_catalog_error(error, StackErrorCode::IllegalModeForKind);
    }

    #[derive(Clone, Copy)]
    enum GuardCase {
        SharedTemporal,
        MigrationAgainstSharedData,
        RedisNeverShared,
        NatsRequired,
        SharedFrontend,
    }

    impl GuardCase {
        const ALL: [Self; 5] = [
            Self::SharedTemporal,
            Self::MigrationAgainstSharedData,
            Self::RedisNeverShared,
            Self::NatsRequired,
            Self::SharedFrontend,
        ];

        const fn code(self) -> GuardCode {
            match self {
                Self::SharedTemporal => GuardCode::SharedTemporalRefused,
                Self::MigrationAgainstSharedData => GuardCode::MigrationAgainstSharedDataRefused,
                Self::RedisNeverShared => GuardCode::RedisNeverShared,
                Self::NatsRequired => GuardCode::NatsRequiredForOutbox,
                Self::SharedFrontend => GuardCode::SharedFrontendIsShared,
            }
        }
    }

    fn guard_case_inputs(case: GuardCase) -> (WorkspaceConfig, ModeSelections) {
        let mut config = workspace_config();
        let mut flags = BTreeMap::new();
        match case {
            GuardCase::SharedTemporal => {
                let mut consumer = config.bindings.remove("worker").expect("worker binding");
                consumer.consumes = vec!["temporal".to_owned()];
                config.bindings.insert("jobs".to_owned(), consumer);
                flags.insert("jobs".to_owned(), BindingMode::Local);
            }
            GuardCase::MigrationAgainstSharedData => {
                config
                    .bindings
                    .get_mut("api")
                    .expect("api binding")
                    .consumes = vec!["postgres".to_owned()];
                flags.insert("api".to_owned(), BindingMode::Local);
            }
            GuardCase::RedisNeverShared => {
                config
                    .state
                    .get_mut("redis")
                    .expect("redis binding")
                    .default_mode = WorkspaceBindingMode::Shared;
                config
                    .bindings
                    .get_mut("api")
                    .expect("api binding")
                    .consumes = vec!["redis".to_owned()];
                flags.insert("api".to_owned(), BindingMode::Local);
            }
            GuardCase::NatsRequired => {
                let mut consumer = config.bindings.remove("worker").expect("worker binding");
                consumer.consumes = vec!["nats".to_owned()];
                config.bindings.insert("event-poller".to_owned(), consumer);
                flags.insert("event-poller".to_owned(), BindingMode::Local);
            }
            GuardCase::SharedFrontend => {
                flags.insert("api".to_owned(), BindingMode::Local);
                let worker = config.bindings.get_mut("worker").expect("worker binding");
                worker.consumes = vec!["web".to_owned()];
                flags.insert("worker".to_owned(), BindingMode::Local);
            }
        }
        (
            config,
            ModeSelections {
                flags,
                env: BTreeMap::new(),
            },
        )
    }

    fn guard_outcome(table: &BindingTable, code: GuardCode) -> &GuardOutcome {
        table
            .guard_outcomes
            .iter()
            .find(|outcome| outcome.guard == code)
            .unwrap_or_else(|| panic!("missing guard outcome {}", code.as_str()))
    }

    #[test]
    fn guard_cases_are_role_derived_and_machine_readable() {
        for case in GuardCase::ALL {
            let (config, selections) = guard_case_inputs(case);
            let table = resolve_modes(&config, "feature/guards", &selections, false)
                .expect("guard case resolves");
            let outcome = guard_outcome(&table, case.code());

            match case {
                GuardCase::SharedTemporal => {
                    let reason = "local queue consumer(s) `jobs` require `temporal` to be `local` to avoid polling shared preprod task queues";
                    assert_eq!(outcome.forced_mode, Some(BindingMode::Local));
                    assert_eq!(outcome.reason, reason);
                    assert_eq!(outcome.severity, GuardSeverity::Force);
                    assert_forced_guard(
                        &table,
                        "temporal",
                        GuardCode::SharedTemporalRefused,
                        BindingMode::Shared,
                        reason,
                    );
                }
                GuardCase::MigrationAgainstSharedData => {
                    assert_eq!(outcome.forced_mode, None);
                    assert_eq!(
                        outcome.reason,
                        "`postgres` is `shared`, so migration-only environment variables are withheld and migration-shaped commands must be refused"
                    );
                    assert_eq!(outcome.severity, GuardSeverity::Force);
                    assert!(binding(&table, "postgres").wire.guard.is_none());
                }
                GuardCase::RedisNeverShared => {
                    let reason = "`redis` must be `local` because shared preprod Redis is passwordless and inaccessible outside its private network";
                    assert_eq!(outcome.reason, reason);
                    assert_forced_guard(
                        &table,
                        "redis",
                        GuardCode::RedisNeverShared,
                        BindingMode::Shared,
                        reason,
                    );
                }
                GuardCase::NatsRequired => {
                    let reason = "local queue consumer(s) `event-poller` consume `nats`, so `nats` is required in `local` mode";
                    assert_eq!(outcome.reason, reason);
                    assert_forced_guard(
                        &table,
                        "nats",
                        GuardCode::NatsRequiredForOutbox,
                        BindingMode::Off,
                        reason,
                    );
                }
                GuardCase::SharedFrontend => {
                    assert_eq!(outcome.forced_mode, None);
                    assert_eq!(
                        outcome.reason,
                        "shared HTTP binding `web` consumes local binding(s) `api`; add `--local web` because shared deployments cannot be repointed per sandbox"
                    );
                    assert_eq!(outcome.severity, GuardSeverity::Warn);
                    let web = binding(&table, "web");
                    assert_eq!(web.wire.mode, BindingMode::Shared);
                    assert_eq!(web.wire.mode_source, ModeSource::Manifest);
                    assert!(web.wire.guard.is_none());
                }
            }
        }
    }

    #[test]
    fn manifest_rejects_missing_explicit_consumes_target_before_guards() {
        let directory = tempdir().expect("workspace tempdir");
        let manifest_path = directory.path().join("repobox.workspace.yml");
        let mut manifest: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&workspace_yaml_without_state("temporal"))
                .expect("parse workspace fixture without temporal");
        manifest["bindings"]["worker"]["consumes"] =
            serde_yaml_ng::Value::Sequence(vec![serde_yaml_ng::Value::String(
                "temporal".to_owned(),
            )]);
        fs::write(
            &manifest_path,
            serde_yaml_ng::to_string(&manifest).expect("serialize invalid topology fixture"),
        )
        .expect("write workspace fixture without temporal");
        let error = WorkspaceContext::load(directory.path())
            .expect_err("manifest cannot reference an undeclared topology target");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert_eq!(error.code, "workspace_manifest_invalid");
        assert!(error.message.contains("`temporal`"));
    }

    #[test]
    fn guard_nats_fires_for_validated_manifest_consumer() {
        let yaml = workspace_yaml_with_binding_consume("worker", "nats");
        let config = WorkspaceConfig::from_yaml(&yaml)
            .expect("queue consumer may consume the declared nats state binding");
        let selections = ModeSelections {
            flags: BTreeMap::from([("worker".to_owned(), BindingMode::Local)]),
            env: BTreeMap::new(),
        };

        let table = resolve_modes(&config, "feature/nats-guard", &selections, false)
            .expect("validated manifest resolves");
        let reason = "local queue consumer(s) `worker` consume `nats`, so `nats` is required in `local` mode";

        assert_eq!(
            guard_outcome(&table, GuardCode::NatsRequiredForOutbox).reason,
            reason
        );
        assert_forced_guard(
            &table,
            "nats",
            GuardCode::NatsRequiredForOutbox,
            BindingMode::Off,
            reason,
        );
    }

    #[test]
    fn guard_rejects_forced_local_targets_without_local_recipes() {
        for case in [
            GuardCase::SharedTemporal,
            GuardCase::NatsRequired,
            GuardCase::RedisNeverShared,
        ] {
            let target = match case {
                GuardCase::SharedTemporal => "temporal",
                GuardCase::NatsRequired => "nats",
                GuardCase::RedisNeverShared => "redis",
                GuardCase::MigrationAgainstSharedData | GuardCase::SharedFrontend => unreachable!(),
            };
            let mut yaml = workspace_yaml_without_state_local(target);
            if matches!(case, GuardCase::NatsRequired) {
                let mut manifest: serde_yaml_ng::Value =
                    serde_yaml_ng::from_str(&yaml).expect("parse modified workspace YAML");
                let bindings = manifest
                    .as_mapping_mut()
                    .expect("workspace fixture root mapping")
                    .get_mut(serde_yaml_ng::Value::String("bindings".to_owned()))
                    .and_then(serde_yaml_ng::Value::as_mapping_mut)
                    .expect("workspace fixture bindings mapping");
                bindings
                    .get_mut(serde_yaml_ng::Value::String("worker".to_owned()))
                    .and_then(serde_yaml_ng::Value::as_mapping_mut)
                    .expect("worker binding")
                    .insert(
                        serde_yaml_ng::Value::String("consumes".to_owned()),
                        serde_yaml_ng::Value::Sequence(vec![serde_yaml_ng::Value::String(
                            "nats".to_owned(),
                        )]),
                    );
                yaml = serde_yaml_ng::to_string(&manifest)
                    .expect("serialize NATS manifest without local recipe");
            }
            let mut config = WorkspaceConfig::from_yaml(&yaml)
                .expect("shared/off state target need not declare a local recipe");
            let consumer = if matches!(case, GuardCase::RedisNeverShared) {
                "api"
            } else {
                "worker"
            };
            config
                .bindings
                .get_mut(consumer)
                .expect("guard consumer")
                .consumes = vec![target.to_owned()];
            let flags = match case {
                GuardCase::SharedTemporal | GuardCase::NatsRequired => {
                    BTreeMap::from([("worker".to_owned(), BindingMode::Local)])
                }
                GuardCase::RedisNeverShared => {
                    BTreeMap::from([("api".to_owned(), BindingMode::Local)])
                }
                GuardCase::MigrationAgainstSharedData | GuardCase::SharedFrontend => unreachable!(),
            };

            let error = resolve_modes(
                &config,
                "feature/missing-local-recipe",
                &ModeSelections {
                    flags: flags.clone(),
                    env: BTreeMap::new(),
                },
                false,
            )
            .expect_err("guard must not force a target without a local recipe");

            assert_catalog_error(error.clone(), StackErrorCode::WorkspaceManifestInvalid);
            assert!(error.message.contains(&format!("`{target}`")));
            assert!(error.message.contains("state binding"));
            assert!(error.message.contains("non-empty image"));

            if matches!(case, GuardCase::SharedTemporal | GuardCase::NatsRequired) {
                let mut already_local_flags = flags;
                already_local_flags.insert(target.to_owned(), BindingMode::Local);
                let error = resolve_modes(
                    &config,
                    "feature/already-local-without-recipe",
                    &ModeSelections {
                        flags: already_local_flags,
                        env: BTreeMap::new(),
                    },
                    false,
                )
                .expect_err("an already-local active guard target must have a local recipe");

                assert_catalog_error(error.clone(), StackErrorCode::WorkspaceManifestInvalid);
                assert!(error.message.contains(&format!("`{target}`")));
                assert!(error.message.contains("state binding"));
                assert!(error.message.contains("non-empty image"));
            }
        }
    }

    #[test]
    fn guard_confirmed_override_preserves_shared_target_without_local_recipe() {
        let yaml = workspace_yaml_without_state_local("temporal");
        let mut config = WorkspaceConfig::from_yaml(&yaml)
            .expect("shared temporal need not declare a local recipe");
        config
            .bindings
            .get_mut("worker")
            .expect("worker binding")
            .consumes = vec!["temporal".to_owned()];
        let selections = ModeSelections {
            flags: BTreeMap::from([
                ("worker".to_owned(), BindingMode::Local),
                ("temporal".to_owned(), BindingMode::Shared),
            ]),
            env: BTreeMap::new(),
        };

        let table = resolve_modes(&config, "feature/confirmed-override", &selections, true)
            .expect("confirmed shared override does not use a local recipe");

        let temporal = binding(&table, "temporal");
        assert_eq!(temporal.wire.mode, BindingMode::Shared);
        assert_eq!(temporal.wire.mode_source, ModeSource::Flag);
        assert!(
            table
                .overridden_guards
                .iter()
                .any(|outcome| outcome.guard == GuardCode::SharedTemporalRefused)
        );
    }

    fn assert_forced_guard(
        table: &BindingTable,
        name: &str,
        code: GuardCode,
        requested_mode: BindingMode,
        reason: &str,
    ) {
        let resolved = binding(table, name);
        assert_eq!(resolved.wire.mode, BindingMode::Local);
        assert_eq!(resolved.wire.mode_source, ModeSource::Guard);
        let application = resolved.wire.guard.as_ref().expect("wire guard");
        assert_eq!(application.code, code);
        assert_eq!(application.forced_mode, BindingMode::Local);
        assert_eq!(application.requested_mode, Some(requested_mode));
        assert_eq!(application.reason, reason);
        assert_eq!(
            application.override_command.as_deref(),
            Some(format!("repobox stack up --shared {name} --yes").as_str())
        );
    }

    #[test]
    fn guard_cases_do_not_fire_without_their_condition() {
        for case in GuardCase::ALL {
            let mut config = workspace_config();
            let mut flags = BTreeMap::new();
            match case {
                GuardCase::SharedTemporal | GuardCase::RedisNeverShared => {}
                GuardCase::MigrationAgainstSharedData => {
                    flags.insert("postgres".to_owned(), BindingMode::Branch);
                }
                GuardCase::NatsRequired => {
                    flags.insert("worker".to_owned(), BindingMode::Local);
                }
                GuardCase::SharedFrontend => {
                    flags.insert("web".to_owned(), BindingMode::Local);
                }
            }
            if matches!(case, GuardCase::RedisNeverShared) {
                config
                    .state
                    .get_mut("redis")
                    .expect("redis binding")
                    .default_mode = WorkspaceBindingMode::Local;
            }
            let table = resolve_modes(
                &config,
                "feature/no-guard",
                &ModeSelections {
                    flags,
                    env: BTreeMap::new(),
                },
                false,
            )
            .expect("non-guard case resolves");
            assert!(
                table
                    .guard_outcomes
                    .iter()
                    .all(|outcome| outcome.guard != case.code()),
                "guard {} unexpectedly fired",
                case.code().as_str()
            );
        }
    }

    #[test]
    fn guard_override_requires_confirmation() {
        for case in [
            GuardCase::SharedTemporal,
            GuardCase::RedisNeverShared,
            GuardCase::NatsRequired,
        ] {
            let (mut config, mut selections) = guard_case_inputs(case);
            let target = match case {
                GuardCase::SharedTemporal => "temporal",
                GuardCase::RedisNeverShared => "redis",
                GuardCase::NatsRequired => "nats",
                GuardCase::MigrationAgainstSharedData | GuardCase::SharedFrontend => unreachable!(),
            };
            // The selected shared mode, not the manifest default, is what turns
            // a force into a confirmation-gated explicit override.
            config
                .state
                .get_mut(target)
                .expect("guarded state binding")
                .default_mode = WorkspaceBindingMode::Local;
            selections
                .flags
                .insert(target.to_owned(), BindingMode::Shared);

            let error = resolve_modes(&config, "feature/guard-confirm", &selections, false)
                .expect_err("explicit shared override requires --yes");
            assert_eq!(error.kind, repobox_core::ErrorKind::Usage);
            assert_eq!(error.code, "confirmation_required");
            assert!(error.message.contains(case.code().as_str()));
            assert!(error.message.contains(&format!("--shared {target}")));
            assert_eq!(
                error.suggestion.as_deref(),
                Some(
                    format!(
                        "Review the risk, then re-run with `--shared {target} --yes` to override this guard."
                    )
                    .as_str()
                )
            );
        }
    }

    #[test]
    fn guard_confirmed_override_retains_reason_and_flag_provenance() {
        for case in [
            GuardCase::SharedTemporal,
            GuardCase::RedisNeverShared,
            GuardCase::NatsRequired,
        ] {
            let (config, mut selections) = guard_case_inputs(case);
            let target = match case {
                GuardCase::SharedTemporal => "temporal",
                GuardCase::RedisNeverShared => "redis",
                GuardCase::NatsRequired => "nats",
                GuardCase::MigrationAgainstSharedData | GuardCase::SharedFrontend => unreachable!(),
            };
            selections
                .flags
                .insert(target.to_owned(), BindingMode::Shared);

            let table = resolve_modes(&config, "feature/guard-override", &selections, true)
                .expect("confirmed override resolves");
            let resolved = binding(&table, target);
            assert_eq!(resolved.wire.mode, BindingMode::Shared);
            assert_eq!(resolved.wire.mode_source, ModeSource::Flag);
            assert!(resolved.wire.guard.is_none());
            let overridden = table
                .overridden_guards
                .iter()
                .find(|outcome| outcome.guard == case.code())
                .expect("overridden guard reason retained");
            assert_eq!(overridden.forced_mode, Some(BindingMode::Local));
            assert!(!overridden.reason.is_empty());
            assert_eq!(overridden.severity, GuardSeverity::Force);
        }
    }

    #[test]
    fn guard_preserves_explicit_non_shared_mode_precedence() {
        let (config, mut selections) = guard_case_inputs(GuardCase::NatsRequired);
        selections.flags.insert("nats".to_owned(), BindingMode::Off);

        let table = resolve_modes(&config, "feature/guard-precedence", &selections, false)
            .expect("explicit non-shared mode remains above guards");
        let nats = binding(&table, "nats");
        assert_eq!(nats.wire.mode, BindingMode::Off);
        assert_eq!(nats.wire.mode_source, ModeSource::Flag);
        assert!(nats.wire.guard.is_none());
        assert!(
            table
                .guard_outcomes
                .iter()
                .all(|outcome| outcome.guard != GuardCode::NatsRequiredForOutbox)
        );
    }

    fn with_api_image(config: &mut WorkspaceConfig, digest: &str) {
        config.bindings.get_mut("api").expect("api fixture").image = Some(ImageBindingConfig {
            registry: "ghcr.io".to_owned(),
            repository: "platform/api".to_owned(),
            tag: Some("preprod".to_owned()),
            digest: Some(digest.to_owned()),
        });
    }

    #[test]
    fn explicit_flags_reject_image_for_stateful_bindings() {
        let context = workspace();
        let mut args = args();
        args.image.push("postgres".to_owned());

        let error = validate_explicit_mode_flags(&context.config, &args).unwrap_err();
        assert_eq!(error.code, "image_mode_illegal_for_state");
        assert_eq!(error.kind, ErrorKind::Usage);
    }

    #[test]
    fn image_flag_resolves_code_binding_and_pins_explicit_digest() {
        let mut config = workspace_config();
        with_api_image(
            &mut config,
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Image)]),
            env: BTreeMap::new(),
        };
        let mut table = resolve_modes(&config, "feature/image-pin", &selections, false)
            .expect("resolve image mode");
        pin_image_bindings(&config, &mut table).expect("pin explicit digest");
        let api = binding(&table, "api");
        assert_eq!(api.wire.mode, BindingMode::Image);
        assert_eq!(api.wire.mode_source, ModeSource::Flag);
        assert_eq!(
            api.wire.image_digest.as_deref(),
            Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn image_config_json_exposes_baked_build_args() {
        let baked = parse_image_build_args(
            br#"{"architecture":"amd64","os":"linux","config":{"Env":["NEXT_PUBLIC_APP_URL=https://baked.example"],"Labels":{"org.repobox.build_arg.HARNESS_REPO_TOKEN":"token-value","unrelated":"ignore-me"}}}"#,
        );
        assert_eq!(
            baked.get("NEXT_PUBLIC_APP_URL").map(String::as_str),
            Some("https://baked.example")
        );
        assert_eq!(
            baked.get("HARNESS_REPO_TOKEN").map(String::as_str),
            Some("token-value")
        );
        assert!(
            !baked.contains_key("unrelated"),
            "unrelated labels must not override baked env"
        );
    }

    #[test]
    fn raw_manifest_json_is_not_treated_as_image_config() {
        let raw_manifest = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:deadbeef","size":1234},"layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"sha256:aaa","size":1}]}"#;
        let value = serde_json::from_slice::<serde_json::Value>(raw_manifest).unwrap();
        assert!(image_inspect_is_raw_manifest(&value));
        let baked = parse_image_build_args(raw_manifest);
        assert!(
            baked.is_empty(),
            "OCI manifest --raw JSON must not be treated as image config: {baked:?}"
        );
        assert!(
            !baked.contains_key("digest") && !baked.contains_key("mediaType"),
            "manifest descriptor fields must not become baked build args"
        );
    }

    #[test]
    fn image_start_constructs_compose_image_binding_from_pinned_digest() {
        let mut config = workspace_config();
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        with_api_image(&mut config, digest);
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Image)]),
            env: BTreeMap::new(),
        };
        let mut table = resolve_modes(&config, "feature/image-start", &selections, false)
            .expect("resolve image mode");
        pin_image_bindings(&config, &mut table).expect("pin explicit digest");
        let services = image_binding_services(
            &config,
            &table,
            &stack_environment_with(
                BTreeMap::from([("NODE_ENV".to_owned(), "production".to_owned())]),
                BTreeMap::new(),
            ),
        )
        .expect("image services");
        assert_eq!(
            services.len(),
            1,
            "image mode must produce a compose service"
        );
        assert_eq!(services[0].name, "api");
        assert_eq!(
            services[0].image_reference(),
            format!("ghcr.io/platform/api@{digest}")
        );
        assert_eq!(services[0].published_port, Some(8000));
        assert_eq!(
            services[0].environment.get("NODE_ENV").map(String::as_str),
            Some("production")
        );
    }

    #[test]
    fn generated_build_arg_is_compared_not_skipped() {
        let mut config = workspace_config();
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        with_api_image(&mut config, digest);
        config.bindings.get_mut("api").expect("api").env.insert(
            "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned(),
            EnvValueConfig {
                value: None,
                generated: Some(GeneratedSecretConfig {
                    stable_per_environment: true,
                    bytes: 32,
                }),
                build_arg: true,
            },
        );
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Image)]),
            env: BTreeMap::new(),
        };
        let mut table = resolve_modes(&config, "feature/image-generated", &selections, false)
            .expect("resolve image mode");
        pin_image_bindings(&config, &mut table).expect("pin explicit digest");
        let generated = resolve_image_build_arg_values(
            config.bindings.get("api").expect("api"),
            &config,
            "feature/image-generated",
            None,
            Some("test-master-key-32-bytes-padded!!"),
            BuildArgAudit::Resolved,
        )
        .expect("derive generated build arg");
        assert_eq!(
            generated
                .get("NEXT_SERVER_ACTIONS_ENCRYPTION_KEY")
                .map(String::as_str),
            Some(
                crate::credentials::derive_stable_secret(
                    b"test-master-key-32-bytes-padded!!",
                    config.workspace.id,
                    "feature/image-generated",
                    "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY",
                )
                .as_str()
            )
        );
        let error = compare_image_build_args(
            config.bindings.get("api").expect("api"),
            &BTreeMap::from([(
                "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned(),
                "other-baked-secret".to_owned(),
            )]),
            &generated,
            BuildArgAudit::Resolved,
        )
        .expect_err("generated secret must be compared");
        assert_eq!(error.code, "image_build_arg_mismatch");
        assert!(
            error.message.contains("NEXT_SERVER_ACTIONS_ENCRYPTION_KEY"),
            "mismatch must name the generated variable: {}",
            error.message
        );
        let _ = table;
    }

    #[test]
    fn missing_baked_build_arg_without_expectation_is_refused() {
        let mut config = workspace_config();
        config.bindings.get_mut("api").expect("api").env.insert(
            "NEXT_PUBLIC_APP_URL".to_owned(),
            EnvValueConfig {
                value: Some("https://local.example".to_owned()),
                generated: None,
                build_arg: true,
            },
        );
        let error = compare_image_build_args(
            config.bindings.get("api").expect("api"),
            &BTreeMap::new(),
            &BTreeMap::from([(
                "NEXT_PUBLIC_APP_URL".to_owned(),
                "https://local.example".to_owned(),
            )]),
            BuildArgAudit::Resolved,
        )
        .expect_err("missing baked value must refuse");
        assert_eq!(error.code, "image_build_arg_mismatch");
        assert!(
            error.message.contains("NEXT_PUBLIC_APP_URL"),
            "{}",
            error.message
        );
    }

    /// A `build_arg: true` entry with no `value`, no `generated`, and no source
    /// in the resolved environment cannot be proven equal to the baked value,
    /// so the resolved audit refuses instead of starting the pinned image.
    #[test]
    fn unresolved_build_arg_is_refused_against_a_baked_value() {
        let mut config = workspace_config();
        config.bindings.get_mut("api").expect("api").env.insert(
            "NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED".to_owned(),
            EnvValueConfig {
                value: None,
                generated: None,
                build_arg: true,
            },
        );
        let baked = BTreeMap::from([(
            "NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED".to_owned(),
            "true".to_owned(),
        )]);
        let error = compare_image_build_args(
            config.bindings.get("api").expect("api"),
            &baked,
            &BTreeMap::new(),
            BuildArgAudit::Resolved,
        )
        .expect_err("an unresolvable build_arg must not bypass validation");
        assert_eq!(error.code, "image_build_arg_mismatch");
        assert!(
            error
                .message
                .contains("NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED"),
            "refusal must name the variable: {}",
            error.message
        );

        // The manifest-only pass runs before secrets are materialized, so it
        // must stay quiet about values it cannot know yet.
        compare_image_build_args(
            config.bindings.get("api").expect("api"),
            &baked,
            &BTreeMap::new(),
            BuildArgAudit::Manifest,
        )
        .expect("the manifest pass cannot know the resolved environment yet");

        // Once the environment supplies the value, the comparison proceeds.
        compare_image_build_args(
            config.bindings.get("api").expect("api"),
            &baked,
            &BTreeMap::from([(
                "NEXT_PUBLIC_GMAIL_WRITEBACK_ENABLED".to_owned(),
                "true".to_owned(),
            )]),
            BuildArgAudit::Resolved,
        )
        .expect("a matching resolved value passes");
    }

    /// The manifest pass runs before the workspace master key is fetched, so a
    /// generated `build_arg` must not abort `stack up --image` before the key is
    /// even available.
    #[test]
    fn generated_build_arg_does_not_demand_a_master_key_in_the_manifest_pass() {
        let mut config = workspace_config();
        config.bindings.get_mut("api").expect("api").env.insert(
            "NEXT_SERVER_ACTIONS_ENCRYPTION_KEY".to_owned(),
            EnvValueConfig {
                value: None,
                generated: Some(GeneratedSecretConfig {
                    stable_per_environment: true,
                    bytes: 32,
                }),
                build_arg: true,
            },
        );
        let values = resolve_image_build_arg_values(
            config.bindings.get("api").expect("api"),
            &config,
            "feature/image-generated",
            None,
            None,
            BuildArgAudit::Manifest,
        )
        .expect("the manifest pass must not require the master key");
        assert!(!values.contains_key("NEXT_SERVER_ACTIONS_ENCRYPTION_KEY"));

        let error = resolve_image_build_arg_values(
            config.bindings.get("api").expect("api"),
            &config,
            "feature/image-generated",
            Some(&BTreeMap::new()),
            None,
            BuildArgAudit::Resolved,
        )
        .expect_err("the resolved pass still requires the master key");
        assert_eq!(error.code, "workspace_master_key_missing");
    }

    fn assert_catalog_error(error: repobox_core::RepoboxError, code: StackErrorCode) {
        assert_eq!(error.code, code.code());
        assert_eq!(error.kind, code.kind());
        assert_eq!(error.suggestion.as_deref(), Some(code.suggestion()));
    }

    /// The whole decision, every row, with no processes and no platform.
    ///
    /// platform#260 was reopened because the first fix left one row wrong: the
    /// supervisor's read-back after committing a restart asked as an *unowned*
    /// caller, so a replacement that had already exited was refused wherever the
    /// platform cannot identify a zombie — macOS, which is where CI runs and
    /// where the flake survived.
    #[test]
    fn the_identity_decision_uses_the_platform_proof_and_falls_back_to_ownership() {
        use super::{
            IdentityClaim::Owned, IdentityClaim::Unowned, ObservedProcess, identity_still_held,
        };

        let mine = "linux-starttime:100";
        let theirs = "linux-starttime:999";

        for claim in [Owned, Unowned] {
            // A running process is decided on its identity, whoever asks.
            assert!(identity_still_held(
                &ObservedProcess::Live(mine.to_owned()),
                mine,
                claim
            ));
            assert!(!identity_still_held(
                &ObservedProcess::Live(theirs.to_owned()),
                mine,
                claim
            ));
            // So is a zombie the platform can still identify. Ownership does not
            // excuse a record that disagrees with the process it names.
            assert!(identity_still_held(
                &ObservedProcess::Zombie(Some(mine.to_owned())),
                mine,
                claim
            ));
            assert!(!identity_still_held(
                &ObservedProcess::Zombie(Some(theirs.to_owned())),
                mine,
                claim
            ));
            // A released pid proves nothing to anyone.
            assert!(!identity_still_held(&ObservedProcess::Absent, mine, claim));
        }

        // The only row where the claim decides: a zombie with no identity to
        // compare. An owner holding an unreaped handle knows the pid cannot have
        // been recycled; a caller holding nothing does not, and fails closed.
        assert!(identity_still_held(
            &ObservedProcess::Zombie(None),
            mine,
            Owned
        ));
        assert!(!identity_still_held(
            &ObservedProcess::Zombie(None),
            mine,
            Unowned
        ));
    }

    /// Block until `pid` is an unreaped zombie, or fail the test.
    ///
    /// `kill(pid, 0)` still succeeds for a zombie — the pid is held until it is
    /// waited on — while `observed_process_start_identity` reports it gone, and
    /// that pair holds on exactly one state. Detecting it, rather than sleeping
    /// long enough for it to be likely, is what makes the tests that call this
    /// deterministic instead of a race with a timer.
    ///
    /// `role` names the process in the failure message only.
    #[cfg(unix)]
    fn wait_for_observable_zombie(pid: u32, role: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let observed = super::observed_process_start_identity(pid)
                .unwrap_or_else(|error| panic!("observe the {role}: {error}"));
            let signalable = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(i32::try_from(pid).expect("pid fits in i32")),
                None,
            )
            .is_ok();
            if observed.is_none() && signalable {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the {role} never became an observable zombie"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A `running` native state naming the given guard and workload, written to
    /// a private directory beside a live control endpoint.
    ///
    /// `verified_native_view` checks more than the workload identity: it wants
    /// the state directory to be exactly 0700 and the endpoint to really be the
    /// private socket the record names. Building both here is what lets the
    /// callers reach the identity check they are actually about.
    ///
    /// The directory and the listener come back with the path because both have
    /// to outlive the read — the recorded socket device and inode are among the
    /// things re-checked, so dropping either would fail the read for an
    /// unrelated reason.
    #[cfg(unix)]
    fn seed_running_native_state(
        invocation_id: &str,
        guard_pid: u32,
        guard_identity: String,
        workload_pid: u32,
        workload_start_identity: String,
    ) -> (
        tempfile::TempDir,
        std::os::unix::net::UnixListener,
        std::path::PathBuf,
    ) {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state.json");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
            .expect("private state directory");
        let endpoint = directory.path().join("api");
        let listener = std::os::unix::net::UnixListener::bind(&endpoint).expect("bind endpoint");
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600))
            .expect("private endpoint");
        let endpoint_metadata = fs::symlink_metadata(&endpoint).expect("endpoint metadata");

        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: invocation_id.to_owned(),
            launch_complete: true,
            status: super::sanitize_status(stack_status_from_table(
                &status_table_with_private_metadata(),
                &BTreeMap::new(),
            )),
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "0".repeat(64),
                phase: super::PersistedProcessPhase::Running,
                supervisor_pid: Some(guard_pid),
                process_group_id: Some(i32::try_from(guard_pid).expect("pid fits in i32")),
                supervisor_start_identity: Some(guard_identity.clone()),
                workload_pid: Some(workload_pid),
                workload_start_identity: Some(workload_start_identity),
                started_at_unix_ms: Some(1),
                native_control: Some(super::PersistedNativeControl {
                    endpoint_name: "api".to_owned(),
                    socket_device: endpoint_metadata.dev(),
                    socket_inode: endpoint_metadata.ino(),
                    phase: super::PersistedNativePhase::Running,
                    restart_generation: 0,
                    group_guard_pid: guard_pid,
                    group_guard_start_identity: guard_identity,
                    old_pid: None,
                    old_start_identity: None,
                    replacement_pid: None,
                    replacement_start_identity: None,
                    replacement_group_guard_pid: None,
                    replacement_group_guard_start_identity: None,
                    gate_released: false,
                    exit_classification: None,
                    terminal_at_unix_ms: None,
                    retention: repobox_process::NativeRetentionCounters::default(),
                }),
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 2,
        };
        super::write_stack_state(&path, &state).expect("seed running state");

        (directory, listener, path)
    }

    /// platform#260: a gated replacement is allowed to exit the instant its
    /// gate opens, and the commit must still be able to adopt it.
    ///
    /// The replacement here becomes a **zombie** — exited, but not reaped,
    /// which is exactly the state the supervisor's own child is in during the
    /// window between `try_wait` reporting "not yet reaped" and the commit
    /// reading the pid back. A zombie holds its pid until it is waited on, so
    /// the pid provably still names our replacement and nothing else; treating
    /// that as "identity changed" is what made
    /// `native_natural_exit_is_terminal_and_reconnectable` flake on the slow
    /// macOS runner, where a `printf; exit 17` workload reliably won the race.
    ///
    /// Deterministic on purpose: it waits for the zombie state to be
    /// *observed* rather than for a race to land.
    #[cfg(unix)]
    #[test]
    fn a_gated_replacement_that_exits_before_the_commit_is_still_adopted() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state.json");

        // A guard that outlives the commit, and a replacement that will not.
        let mut guard = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec sleep 60")
            .spawn()
            .expect("spawn group guard");
        // Gated on stdin exactly as a real replacement is: it stays alive to be
        // recorded, and exits the moment the gate closes. That is what makes
        // this test deterministic instead of a race the fast machine wins.
        let mut replacement = Command::new("/bin/sh")
            .arg("-c")
            .arg("read gate; exit 0")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn replacement");
        let guard_pid = guard.id();
        let replacement_pid = replacement.id();

        let cleanup = |guard: &mut std::process::Child| {
            let _ = guard.kill();
            let _ = guard.wait();
        };
        let guard_identity = match super::process_start_identity(guard_pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(&mut guard);
                let _ = replacement.wait();
                panic!("guard identity: {error}");
            }
        };

        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-00000000260a".to_owned(),
            launch_complete: true,
            status: super::sanitize_status(stack_status_from_table(
                &status_table_with_private_metadata(),
                &BTreeMap::new(),
            )),
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "0".repeat(64),
                phase: super::PersistedProcessPhase::Running,
                supervisor_pid: Some(guard_pid),
                process_group_id: Some(i32::try_from(guard_pid).expect("pid fits in i32")),
                supervisor_start_identity: Some(guard_identity.clone()),
                workload_pid: Some(guard_pid),
                workload_start_identity: Some(guard_identity.clone()),
                started_at_unix_ms: Some(1),
                native_control: Some(super::PersistedNativeControl {
                    endpoint_name: "api".to_owned(),
                    socket_device: 1,
                    socket_inode: 1,
                    phase: super::PersistedNativePhase::RestartIntent,
                    restart_generation: 1,
                    group_guard_pid: guard_pid,
                    group_guard_start_identity: guard_identity.clone(),
                    // The outgoing workload. Its identity is irrelevant to this
                    // test; `RestartIntent` simply requires one to be recorded.
                    old_pid: Some(guard_pid),
                    old_start_identity: Some(guard_identity.clone()),
                    replacement_pid: None,
                    replacement_start_identity: None,
                    replacement_group_guard_pid: None,
                    replacement_group_guard_start_identity: None,
                    gate_released: false,
                    exit_classification: None,
                    terminal_at_unix_ms: None,
                    retention: repobox_process::NativeRetentionCounters::default(),
                }),
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 2,
        };
        super::write_stack_state(&path, &state).expect("seed gated state");

        // Record the replacement while it is unambiguously alive, exactly as
        // the supervisor does before it opens the gate.
        super::record_native_restart_gated(&path, "api", 1, replacement_pid, guard_pid)
            .expect("record the gated replacement");

        // Open the gate. Nothing reaps the replacement, so it can only become a
        // zombie — which is precisely the state the supervisor's own child is
        // in for the width of the window this test is about.
        drop(replacement.stdin.take());

        wait_for_observable_zombie(replacement_pid, "replacement");

        let committed = super::commit_native_restart(&path, "api", 1);
        cleanup(&mut guard);
        let _ = replacement.wait();
        committed.expect("a replacement that exited before the commit is still ours to adopt");

        let after = super::read_stack_state(&path).expect("read committed state");
        let native = after.processes[0]
            .native_control
            .as_ref()
            .expect("native control");
        assert_eq!(native.phase, super::PersistedNativePhase::Running);
        assert_eq!(after.processes[0].workload_pid, Some(replacement_pid));
    }

    /// The other half of the contract: tolerating a zombie must not turn the
    /// check into a rubber stamp.
    ///
    /// Here the replacement is **reaped** before the commit, so its pid is
    /// released and may already belong to someone else. Ownership no longer
    /// proves anything, and the strict commit must still refuse. (The
    /// supervisor never reaches this state by accident: a caller that reaped
    /// its own replacement takes `commit_owned_exited_native_restart`, where
    /// the reap is the proof.)
    #[cfg(unix)]
    #[test]
    fn a_released_replacement_pid_is_still_refused() {
        let directory = tempfile::tempdir().expect("state directory");
        let path = directory.path().join("state.json");

        let mut guard = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec sleep 60")
            .spawn()
            .expect("spawn group guard");
        let mut replacement = Command::new("/bin/sh")
            .arg("-c")
            .arg("read gate; exit 0")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn replacement");
        let guard_pid = guard.id();
        let replacement_pid = replacement.id();
        let cleanup = |guard: &mut std::process::Child| {
            let _ = guard.kill();
            let _ = guard.wait();
        };
        let guard_identity = match super::process_start_identity(guard_pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(&mut guard);
                let _ = replacement.wait();
                panic!("guard identity: {error}");
            }
        };

        let state = super::PersistedStackState {
            state_version: super::STACK_STATE_VERSION,
            invocation_id: "00000000-0000-4000-8000-00000000260b".to_owned(),
            launch_complete: true,
            status: super::sanitize_status(stack_status_from_table(
                &status_table_with_private_metadata(),
                &BTreeMap::new(),
            )),
            processes: vec![super::PersistedProcessState {
                binding: "api".to_owned(),
                launch_token_sha256: "0".repeat(64),
                phase: super::PersistedProcessPhase::Running,
                supervisor_pid: Some(guard_pid),
                process_group_id: Some(i32::try_from(guard_pid).expect("pid fits in i32")),
                supervisor_start_identity: Some(guard_identity.clone()),
                workload_pid: Some(guard_pid),
                workload_start_identity: Some(guard_identity.clone()),
                started_at_unix_ms: Some(1),
                native_control: Some(super::PersistedNativeControl {
                    endpoint_name: "api".to_owned(),
                    socket_device: 1,
                    socket_inode: 1,
                    phase: super::PersistedNativePhase::RestartIntent,
                    restart_generation: 1,
                    group_guard_pid: guard_pid,
                    group_guard_start_identity: guard_identity.clone(),
                    old_pid: Some(guard_pid),
                    old_start_identity: Some(guard_identity.clone()),
                    replacement_pid: None,
                    replacement_start_identity: None,
                    replacement_group_guard_pid: None,
                    replacement_group_guard_start_identity: None,
                    gate_released: false,
                    exit_classification: None,
                    terminal_at_unix_ms: None,
                    retention: repobox_process::NativeRetentionCounters::default(),
                }),
            }],
            runtimes: Vec::new(),
            recorded_at_unix_ms: 2,
        };
        super::write_stack_state(&path, &state).expect("seed gated state");
        super::record_native_restart_gated(&path, "api", 1, replacement_pid, guard_pid)
            .expect("record the gated replacement");

        // Open the gate and reap, which releases the pid.
        drop(replacement.stdin.take());
        replacement.wait().expect("reap the replacement");

        let committed = super::commit_native_restart(&path, "api", 1);
        cleanup(&mut guard);
        let error = committed.expect_err("a released pid proves nothing about ownership");
        assert_eq!(error.message, "Native gated replacement identity changed");
    }

    /// A reader may see a workload in the window between it exiting and its
    /// supervisor reaping it, which is the moment an operator is most likely to
    /// run `stack status` or `stack logs`. That must not answer
    /// `stack_state_invalid`.
    ///
    /// Linux-only because the proof is: a zombie keeps its `starttime`, so the
    /// recorded identity still matches and a recycled pid would not. macOS
    /// cannot see a zombie through `pidinfo`, so it has no such proof and fails
    /// closed — the behaviour every reader had before.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_journal_read_accepts_a_workload_that_exited_but_is_provably_the_same() {
        let mut guard = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec sleep 60")
            .spawn()
            .expect("spawn group guard");
        let mut workload = Command::new("/bin/sh")
            .arg("-c")
            .arg("read gate; exit 0")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn workload");
        let guard_pid = guard.id();
        let workload_pid = workload.id();
        let cleanup = |guard: &mut std::process::Child| {
            let _ = guard.kill();
            let _ = guard.wait();
        };
        let guard_identity = match super::process_start_identity(guard_pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(&mut guard);
                let _ = workload.wait();
                panic!("guard identity: {error}");
            }
        };
        let workload_identity = match super::process_start_identity(workload_pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(&mut guard);
                let _ = workload.wait();
                panic!("workload identity: {error}");
            }
        };

        let (_directory, _listener, path) = seed_running_native_state(
            "00000000-0000-4000-8000-00000000260c",
            guard_pid,
            guard_identity,
            workload_pid,
            workload_identity,
        );

        drop(workload.stdin.take());
        wait_for_observable_zombie(workload_pid, "workload");

        let view = super::native_journal_view(&path, "api");
        cleanup(&mut guard);
        let _ = workload.wait();
        view.expect("a zombie whose recorded identity still matches is readable");
    }

    /// The row the reopened platform#260 was actually failing on, and the only
    /// test here that fails on `main` — on macOS.
    ///
    /// The supervisor commits a restart and immediately reads the state back to
    /// build its response. The replacement it just adopted is allowed to have
    /// exited already, so that read sees a zombie. Asking as an unowned caller,
    /// as `main` does, refuses it wherever the platform cannot identify a zombie
    /// — which is macOS, and which is why the commit fix alone left the flake in
    /// place there.
    ///
    /// Runs on both platforms deliberately. On Linux it passes either way, since
    /// a zombie's `starttime` survives and the identity matches; on macOS it is
    /// the regression check, and macOS CI is where this is really proven.
    #[cfg(unix)]
    #[test]
    fn a_supervisor_read_back_accepts_a_workload_it_still_holds() {
        let mut guard = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec sleep 60")
            .spawn()
            .expect("spawn group guard");
        let mut workload = Command::new("/bin/sh")
            .arg("-c")
            .arg("read gate; exit 0")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn workload");
        let guard_pid = guard.id();
        let workload_pid = workload.id();
        let cleanup = |guard: &mut std::process::Child| {
            let _ = guard.kill();
            let _ = guard.wait();
        };
        let guard_identity = match super::process_start_identity(guard_pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(&mut guard);
                let _ = workload.wait();
                panic!("guard identity: {error}");
            }
        };
        let workload_identity = match super::process_start_identity(workload_pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(&mut guard);
                let _ = workload.wait();
                panic!("workload identity: {error}");
            }
        };

        let (_directory, _listener, path) = seed_running_native_state(
            "00000000-0000-4000-8000-00000000260e",
            guard_pid,
            guard_identity,
            workload_pid,
            workload_identity,
        );

        drop(workload.stdin.take());
        wait_for_observable_zombie(workload_pid, "workload");

        let view = super::native_journal_view_owned(&path, "api");
        cleanup(&mut guard);
        let _ = workload.wait();
        view.expect("the supervisor still holds this workload, so its pid is its own");
    }

    /// The other side of that: a reader owns nothing, so a pid it cannot match
    /// must still be refused. Here the recorded identity belongs to a process
    /// that is gone, which is indistinguishable from a pid handed to someone
    /// else — and treating it as the workload would report a stranger's process
    /// as the stack's.
    #[cfg(unix)]
    #[test]
    fn a_journal_read_refuses_a_workload_pid_it_cannot_match() {
        let mut guard = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec sleep 60")
            .spawn()
            .expect("spawn group guard");
        let guard_pid = guard.id();
        let cleanup = |guard: &mut std::process::Child| {
            let _ = guard.kill();
            let _ = guard.wait();
        };
        let guard_identity = match super::process_start_identity(guard_pid) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(&mut guard);
                panic!("guard identity: {error}");
            }
        };

        // A workload that has been fully reaped: its pid is released, so the
        // recorded identity can no longer be matched against anything.
        let mut workload = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn workload");
        let workload_pid = workload.id();
        workload.wait().expect("reap the workload");

        let (_directory, _listener, path) = seed_running_native_state(
            "00000000-0000-4000-8000-00000000260d",
            guard_pid,
            guard_identity,
            workload_pid,
            "linux-starttime:1".to_owned(),
        );

        let view = super::native_journal_view(&path, "api");
        cleanup(&mut guard);
        let error = view.expect_err("an unmatchable pid must not pass as the workload");
        assert_eq!(
            error.message,
            "Native workload identity is stale or has been reused"
        );
    }
}
