use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::{Path, PathBuf};

use repobox_core::identity::{namespace_prefix, validate_environment_name};
use repobox_core::paths::RepoboxPaths;
use repobox_core::stack::{BindingKind, BindingMode, IsolationPlan, ModeSource, StackBinding};
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::workspace::{
    self, BindingRole, EnvValueConfig, StateEnvBinding, WorkspaceConfig,
};
use repobox_core::{ErrorKind, RepoboxError, Result};

use crate::cli::{Cli, StackCommand, StackUpArgs};
use crate::output::Output;

/// A discovered, parsed workspace and the local paths used for its durable state.
#[derive(Clone, Debug)]
// The resolver packages consume all four fields; P1A-6 only needs `config` at dispatch time.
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
    publish_templates: BTreeMap<String, String>,
    attachment_env: BTreeMap<String, AttachmentConfig>,
    build_arg_names: BTreeSet<String>,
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
}

/// Inputs at the two user-controlled precedence levels. Keeping these maps
/// separate is what preserves `ModeSource::Flag` versus `ModeSource::Env`.
#[derive(Clone, Debug, Default)]
struct ModeSelections {
    flags: BTreeMap<String, BindingMode>,
    env: BTreeMap<String, BindingMode>,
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
        BindingMode::Off => "off",
    }
}

fn explicit_mode_selections(args: &StackUpArgs) -> Result<BTreeMap<String, BindingMode>> {
    let mut selections = BTreeMap::new();
    for (mode, names) in [
        (BindingMode::Shared, args.shared.as_slice()),
        (BindingMode::Local, args.local.as_slice()),
        (BindingMode::Branch, args.branch.as_slice()),
        (BindingMode::Hosted, args.hosted.as_slice()),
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
) -> Result<BTreeMap<String, BindingMode>> {
    let mut selections = BTreeMap::new();
    for (variable, mode, value) in [
        ("REPOBOX_LOCAL", BindingMode::Local, local),
        ("REPOBOX_BRANCH", BindingMode::Branch, branch),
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
) -> Result<BindingTable> {
    validate_environment_name(environment)?;
    validate_selection_names(manifest, selections)?;

    let namespace = namespace_prefix(manifest.workspace.id, environment)?;
    let namespace_env = manifest
        .state
        .values()
        .filter_map(|binding| binding.namespace_env.as_ref())
        .map(|name| (name.clone(), namespace.clone()))
        .collect();
    let isolation = IsolationPlan {
        namespace: namespace.clone(),
        namespace_env,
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
            BindingMode::Local => binding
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
            },
            role: Some(binding.role),
            consumes: binding.consumes.clone(),
            publish_templates: binding.publishes.clone(),
            attachment_env,
            build_arg_names,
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
            },
            role: None,
            consumes: Vec::new(),
            publish_templates: BTreeMap::new(),
            attachment_env,
            build_arg_names: BTreeSet::new(),
        });
    }

    bindings.sort_by(|left, right| left.wire.name.cmp(&right.wire.name));
    Ok(BindingTable {
        workspace: manifest.workspace.name.clone(),
        environment: environment.to_owned(),
        bindings,
        isolation,
    })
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

/// Dispatch a `repobox stack` subcommand.
///
/// This is the seam that the sandboxed-stacks rollout fills in: P1A-6 adds
/// workspace loading and explicit flag validation, and the P1B packages add
/// mode resolution, guards, and preprod materialization. Until then every verb returns
/// a stable `stack_not_implemented` runtime error so agents get a predictable
/// contract instead of a panic.
// The `async` signature is the seam P1A-6 and P1B fill with awaited work.
#[allow(clippy::unused_async)]
pub async fn dispatch(
    _cli: &Cli,
    _output: &Output,
    repository: &Path,
    command: StackCommand,
) -> Result<()> {
    let context = WorkspaceContext::load(repository)?;
    let verb = match &command {
        StackCommand::Up(args) => {
            validate_explicit_mode_flags(&context.config, args)?;
            let environment = match args.environment.environment.as_deref() {
                Some(environment) => {
                    validate_environment_name(environment)?;
                    environment.to_owned()
                }
                None => crate::git::current_environment(repository).await?,
            };
            let flags = explicit_mode_selections(args)?;
            let local =
                env::var_os("REPOBOX_LOCAL").map(|value| value.to_string_lossy().into_owned());
            let branch =
                env::var_os("REPOBOX_BRANCH").map(|value| value.to_string_lossy().into_owned());
            let environment_selections =
                environment_mode_selections(local.as_deref(), branch.as_deref())?;
            let _binding_table = resolve_modes(
                &context.config,
                &environment,
                &ModeSelections {
                    flags,
                    env: environment_selections,
                },
            )?;
            "up"
        }
        StackCommand::Down(_) => "down",
        StackCommand::Status(_) => "status",
        StackCommand::Url(_) => "url",
        StackCommand::Exec(_) => "exec",
        StackCommand::List(_) => "list",
        StackCommand::Prune(_) => "prune",
        StackCommand::Logs(_) => "logs",
        StackCommand::Restart(_) => "restart",
    };
    Err(RepoboxError::new(
        ErrorKind::Runtime,
        "stack_not_implemented",
        format!("`repobox stack {verb}` is not implemented yet"),
    )
    .with_suggestion(
        "Track the sandboxed-stacks rollout; `repobox stack` lands across the P1A-6 and P1B packages.",
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;

    use repobox_core::stack::{BindingMode, ModeSource};
    use repobox_core::stack_errors::StackErrorCode;
    use repobox_core::workspace::{StateEnvBinding, WorkspaceConfig};
    use tempfile::tempdir;

    use super::{
        AttachmentConfig, BindingTable, ModeSelections, ResolvedBinding, WorkspaceContext,
        environment_mode_selections, explicit_mode_selections, resolve_modes,
        validate_explicit_mode_flags,
    };
    use crate::cli::{EnvironmentSelector, StackUpArgs};

    const WORKSPACE_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/neura-workspace/repobox.workspace.yml"
    ));

    fn args() -> StackUpArgs {
        StackUpArgs {
            environment: EnvironmentSelector::default(),
            local: Vec::new(),
            shared: Vec::new(),
            branch: Vec::new(),
            hosted: Vec::new(),
            off: Vec::new(),
            image: Vec::new(),
            write: false,
            detach: false,
            no_tui: false,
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
    fn environment_variables_are_separate_mode_inputs() {
        let mut args = args();
        args.shared.push("api".to_owned());

        let flags = explicit_mode_selections(&args).expect("explicit selections");
        let env = environment_mode_selections(Some("web, worker"), Some("postgres"))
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

        let table =
            resolve_modes(&config, "feature/mode-precedence", &selections).expect("resolve modes");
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

        let table = resolve_modes(&config, "feature/resolver", &selections).expect("resolve modes");

        assert_eq!(table.workspace, "platform");
        assert_eq!(table.environment, "feature/resolver");
        assert!(table.isolation.namespace.starts_with("rbx-0a6d2cb9-"));
        assert_eq!(
            table.isolation.namespace_env,
            BTreeMap::from([
                (
                    "REDIS_KEY_PREFIX".to_owned(),
                    table.isolation.namespace.clone()
                ),
                (
                    "S3_KEY_PREFIX".to_owned(),
                    table.isolation.namespace.clone()
                ),
                (
                    "NEURA_TEMPORAL_NAMESPACE".to_owned(),
                    table.isolation.namespace.clone()
                ),
            ])
        );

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
        let table = resolve_modes(&config, "feature/metadata", &ModeSelections::default())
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
    fn resolve_modes_rejects_unknown_binding_with_catalog_error() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::new(),
            env: BTreeMap::from([("missing".to_owned(), BindingMode::Local)]),
        };

        let error = resolve_modes(&config, "feature/unknown", &selections).unwrap_err();
        assert_catalog_error(error, StackErrorCode::UnknownBinding);
    }

    #[test]
    fn resolve_modes_rejects_illegal_code_mode_with_catalog_error() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::from([("api".to_owned(), BindingMode::Branch)]),
            env: BTreeMap::new(),
        };

        let error = resolve_modes(&config, "feature/illegal", &selections).unwrap_err();
        assert_catalog_error(error, StackErrorCode::IllegalModeForKind);
    }

    #[test]
    fn resolve_modes_rejects_illegal_state_mode_with_catalog_error() {
        let config = workspace_config();
        let selections = ModeSelections {
            flags: BTreeMap::from([("postgres".to_owned(), BindingMode::Hosted)]),
            env: BTreeMap::new(),
        };

        let error = resolve_modes(&config, "feature/illegal", &selections).unwrap_err();
        assert_catalog_error(error, StackErrorCode::IllegalModeForKind);
    }

    fn assert_catalog_error(error: repobox_core::RepoboxError, code: StackErrorCode) {
        assert_eq!(error.code, code.code());
        assert_eq!(error.kind, code.kind());
        assert_eq!(error.suggestion.as_deref(), Some(code.suggestion()));
    }
}
