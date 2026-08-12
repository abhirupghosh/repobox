use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use repobox_core::paths::RepoboxPaths;
use repobox_core::stack::BindingMode;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::workspace::{self, WorkspaceConfig};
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
    use std::fs;

    use repobox_core::stack_errors::StackErrorCode;
    use tempfile::tempdir;

    use super::{WorkspaceContext, validate_explicit_mode_flags};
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

    fn assert_catalog_error(error: repobox_core::RepoboxError, code: StackErrorCode) {
        assert_eq!(error.code, code.code());
        assert_eq!(error.kind, code.kind());
        assert_eq!(error.suggestion.as_deref(), Some(code.suggestion()));
    }
}
