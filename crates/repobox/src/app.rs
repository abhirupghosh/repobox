use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use clap::CommandFactory;
use repobox_core::config::{RemoteServiceConfig, RepoboxConfig, RuntimeConfig};
use repobox_core::jobs::{JobKind, JobStatus};
use repobox_core::paths::RepoboxPaths;
use repobox_core::provider::DatabaseProvider;
use repobox_core::runtime::RuntimeDriver;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::state::EnvironmentStatus;
use repobox_core::workspace::{self, StateBranchConfig, WORKSPACE_FILE_NAME, WorkspaceConfig};
use repobox_core::{ErrorKind, RepoboxError, Result};
#[cfg(unix)]
use repobox_process::configure_native_process_group;
use repobox_process::{
    InterruptDelivery, NativeControlRequest, NativeControlResponse, NativeLogAssembler,
    NativeLogRing, NativeLogStream, RuntimeChildControl, RuntimeLogDriver, RuntimeLogOptions,
    RuntimeLogStream, cancellation_requested, native_control_state_invalid,
    native_runtime_forced_cleanup_incomplete,
};
use repobox_provider_planetscale::{
    PlanetScaleClient, PlanetScaleCredentials, PlanetScaleDeviceAuth,
};
use repobox_provider_xata::{XataClient, XataCredentials, XataDefaults};
use repobox_runtime_compose::{ComposeRuntime, detect_configuration};
use repobox_runtime_native::NativeRuntime;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command as TokioCommand;
use tokio::sync::{Notify, Semaphore, mpsc};
use uuid::Uuid;

use crate::cli::{
    AuthCommand, BootstrapChoice, Cli, Command, CompletionShell, ConfigCommand, EnvCommand,
    HelpArgs, InitArgs, InitRuntime, JobCommand, ServiceCommand, StackCommand, TelemetryCommand,
};
use crate::context::{ProjectContext, requested_repository};
use crate::credentials::CredentialStore;
use crate::environment::{
    EnvironmentManager, OperationCancellation, ProvisionOptions,
    guard_run_against_unresolved_mutation, job_store, state_for_environment, state_store,
    stored_environment_variables,
};
use crate::initialize;
use crate::output::Output;
use crate::tui::{DashboardEvent, DashboardOptions};

pub async fn run(cli: Cli, output: &Output, cancellation: &OperationCancellation) -> Result<()> {
    maybe_update_notice(&cli, output).await;
    let repository = requested_repository(cli.repo.as_ref())?;
    match cli.command.clone().expect("main checks for a command") {
        Command::Init(args) => init(&cli, output, &repository, &args).await,
        Command::Run(args) => run_project(&cli, output, &repository, &args, cancellation).await,
        Command::Stop(selector) => stop_project(&cli, output, &repository, &selector).await,
        Command::Pull(args) => pull(&cli, output, &repository, &args, cancellation).await,
        Command::Status(selector) => {
            status(output, &repository, selector.environment.as_deref()).await
        }
        Command::Logs(args) => {
            logs(
                output,
                &repository,
                args.environment.environment.as_deref(),
                args.service.as_deref(),
                args.follow,
                args.tail,
            )
            .await
        }
        Command::Stack(command) => {
            let mut operation = Box::pin(stack_command(
                &cli,
                output,
                &repository,
                command,
                cancellation,
            ));
            tokio::select! {
                result = operation.as_mut() => result,
                () = stack_termination_signal() => {
                    cancellation.cancel();
                    operation.await
                }
            }
        }
        Command::Browser(command) => {
            crate::browser::browser_command(&cli, output, &repository, command).await
        }
        Command::Evidence(command) => {
            crate::browser::evidence_command(&cli, output, &repository, command).await
        }
        Command::Auth(command) => auth(&cli, output, &repository, command).await,
        Command::Env(command) => {
            environment(&cli, output, &repository, command, cancellation).await
        }
        Command::Service(command) => service(&cli, output, &repository, command).await,
        Command::Job(command) => jobs(&cli, output, &repository, command, cancellation).await,
        Command::Config(command) => config(&cli, output, &repository, command).await,
        Command::Telemetry(command) => telemetry(&cli, output, command),
        Command::Update(args) => update(&cli, output, args.check).await,
        Command::Doctor(args) => doctor(output, &repository, args.online).await,
        Command::Completion(args) => completion(output, args.shell),
        Command::AgentContext(args) => agent_context(output, &repository, args.schemas).await,
        Command::Help(args) => help(output, &args),
    }
}

async fn stack_command(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: StackCommand,
    cancellation: &OperationCancellation,
) -> Result<()> {
    Box::pin(stack_command_with_factory(
        cli,
        output,
        repository,
        command,
        cancellation,
        &ProductionRemoteStackFactory,
    ))
    .await
}

/// Where `stack list --remote` and `stack prune` read their Xata coordinates.
///
/// These two commands never resolve a workspace environment, so unlike the rest
/// of `stack` they still accept a legacy `.repobox.yml` project. When a
/// `repobox.workspace.yml` is discoverable at or above the working directory the
/// workspace manifest wins, no matter how much closer a `.repobox.yml` sits:
/// sandbox branches on those targets are stamped with `workspace.id`, so the
/// reap identity gate can only match when its anchor is read from the same file
/// the stamps were written from.
enum RemoteRegistryContext {
    Project(ProjectContext),
    Workspace(WorkspaceRegistryContext),
}

/// The workspace manifest reduced to what the remote registry needs: one
/// secret-free Xata descriptor and the workspace identity anchor.
struct WorkspaceRegistryContext {
    workspace_root: PathBuf,
    paths: RepoboxPaths,
    workspace_id: Uuid,
    remote: RemoteServiceConfig,
}

impl RemoteRegistryContext {
    fn load(repository: &Path) -> Result<Self> {
        if repobox_core::workspace::discover(repository).is_none() {
            return ProjectContext::load(repository).map(Self::Project);
        }
        // Past this point a manifest exists, so every failure has to name the
        // manifest. Falling back to `.repobox.yml` here would report
        // `config_not_found` for a workspace that is merely malformed.
        let workspace = crate::stack::WorkspaceContext::load(repository)?;
        let descriptor = workspace
            .config
            .state
            .get("postgres")
            .and_then(|state| state.branch.as_ref())
            .ok_or_else(|| {
                StackErrorCode::WorkspaceBranchXataInvalid.error(
                    "remote sandbox listing and pruning require a strict Xata descriptor at `state.postgres.branch`",
                )
            })?;
        Ok(Self::Workspace(WorkspaceRegistryContext {
            remote: descriptor.xata_remote()?,
            workspace_id: workspace.config.workspace.id,
            workspace_root: workspace.workspace_root,
            paths: workspace.paths,
        }))
    }

    fn repository(&self) -> &Path {
        match self {
            Self::Project(project) => &project.repository,
            Self::Workspace(workspace) => &workspace.workspace_root,
        }
    }

    fn paths(&self) -> &RepoboxPaths {
        match self {
            Self::Project(project) => &project.paths,
            Self::Workspace(workspace) => &workspace.paths,
        }
    }

    /// The anchor the reap identity gate compares stamps against.
    fn project_id(&self) -> Uuid {
        match self {
            Self::Project(project) => project.config.project.id,
            Self::Workspace(workspace) => workspace.workspace_id,
        }
    }

    fn targets(&self) -> Result<Vec<crate::stack::RemoteStackTarget>> {
        match self {
            Self::Project(project) => crate::stack::remote_xata_targets(&project.config),
            Self::Workspace(workspace) => crate::stack::xata_targets([&workspace.remote]),
        }
    }
}

trait RemoteStackFactory: Send + Sync {
    fn confirm_prune(&self, cli: &Cli) -> Result<()>;

    fn provider(&self, context: &RemoteRegistryContext) -> Result<Box<dyn DatabaseProvider>>;

    fn stamp_runner(&self) -> &dyn crate::stamp::StampRunner;

    fn paths(&self, context: &RemoteRegistryContext) -> RepoboxPaths;

    /// Whether a Modal credential is resolvable for this run. Overridden in
    /// tests to pin a credential posture without mutating the process
    /// environment every other test in the binary shares.
    fn modal_credentials_present(&self) -> bool {
        crate::remote_credentials::modal_credentials_present()
    }
}

struct ProductionRemoteStackFactory;

impl RemoteStackFactory for ProductionRemoteStackFactory {
    fn confirm_prune(&self, cli: &Cli) -> Result<()> {
        confirm(
            cli,
            "Prune identity-verified expired Xata sandbox branches and reap expired hosted Modal sandboxes?",
        )
    }

    fn provider(&self, context: &RemoteRegistryContext) -> Result<Box<dyn DatabaseProvider>> {
        let store = credential_store(context.paths());
        match context {
            // A workspace manifest carries no credential, so the registry reads
            // the same store `.repobox.yml` projects do rather than the
            // Infisical bundle `stack up --branch` materializes.
            RemoteRegistryContext::Workspace(workspace) => {
                let (credentials, _) = store.xata_credentials()?;
                construct_xata_client(&workspace.remote, credentials)
            }
            RemoteRegistryContext::Project(project) => provider(&project.config, &store),
        }
    }

    fn stamp_runner(&self) -> &dyn crate::stamp::StampRunner {
        &crate::stamp::MANAGED_STAMP_RUNNER
    }

    fn paths(&self, context: &RemoteRegistryContext) -> RepoboxPaths {
        context.paths().clone()
    }
}

async fn stack_command_with_factory(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: StackCommand,
    cancellation: &OperationCancellation,
    factory: &dyn RemoteStackFactory,
) -> Result<()> {
    let remote_registry = matches!(&command, StackCommand::List(args) if args.remote)
        || matches!(&command, StackCommand::Prune(_));
    if !remote_registry {
        let workspace = crate::stack::WorkspaceContext::load(repository)?;
        if let StackCommand::Up(args) = &command {
            let mut peek = args.clone();
            let hosted = crate::stack::take_hosted_runtime(&workspace.config, &mut peek, output)?;
            if hosted.is_some() && !cli.dry_run {
                return Box::pin(crate::stack::dispatch(
                    cli,
                    output,
                    repository,
                    command,
                    cancellation,
                ))
                .await;
            }
        }
        if !crate::stack::command_requests_workspace_branch(&workspace.config, &command) {
            return Box::pin(crate::stack::dispatch(
                cli,
                output,
                repository,
                command,
                cancellation,
            ))
            .await;
        }
        confirm_workspace_branch(cli)?;
        if cli.dry_run {
            return Box::pin(crate::stack::dispatch(
                cli,
                output,
                repository,
                command,
                cancellation,
            ))
            .await;
        }
        let descriptor = workspace
            .config
            .state
            .get("postgres")
            .and_then(|state| state.branch.as_ref())
            .ok_or_else(|| {
                StackErrorCode::WorkspaceBranchXataInvalid
                    .error("postgres branch mode requires a strict Xata descriptor")
            })?;
        let requested_environment = match &command {
            StackCommand::Up(args) => args.environment.environment.as_deref(),
            StackCommand::Exec(args) => args.environment.environment.as_deref(),
            _ => None,
        };
        let selected_environment =
            crate::stack::selected_environment(repository, requested_environment, false).await?;
        descriptor.validate_target(&selected_environment)?;
        let api_key =
            crate::stack::materialize_workspace_xata_api_key(&workspace.config, cancellation)
                .await?;
        let materialized_at = Instant::now();
        let remote = descriptor.xata_remote()?;
        let provider = workspace_xata_client(
            descriptor,
            &remote,
            FreshWorkspaceXataCredential {
                api_key: &api_key,
                materialized_at,
            },
            Instant::now(),
        )?;
        let parents = provider
            .list_branches(&descriptor.organization, &descriptor.project)
            .await?
            .into_iter()
            .filter(|branch| branch.name == descriptor.base_branch)
            .collect::<Vec<_>>();
        let [parent] = parents.as_slice() else {
            return Err(StackErrorCode::WorkspaceBranchIdentityUnverified.error(
                "the configured Xata base branch did not resolve to exactly one immutable ID",
            ));
        };
        return Box::pin(crate::stack::dispatch_with_workspace_branch(
            cli,
            output,
            repository,
            command,
            cancellation,
            Some(crate::stack::WorkspaceBranchDependencies {
                provider: provider.as_ref(),
                stamp_runner: factory.stamp_runner(),
                parent_id: parent.id.clone(),
            }),
        ))
        .await;
    }
    let modal = factory.modal_credentials_present();
    if matches!(&command, StackCommand::Prune(_)) {
        // Resolve every refusal/approval before configuration-derived remote
        // dependencies, credentials, provider creation, jobs, or networking.
        // Dry-run never prompts.
        factory.confirm_prune(cli)?;
    }

    // This provider gate is deliberately before CredentialStore construction:
    // local stack commands and unsupported remote configurations must not load
    // a secret or authenticate just because a user asked for registry help.
    //
    // Which refusals divert to the hosted-only prune is decided by what the
    // refusal *means* (`xata_registry_absent`), never by which call raised it:
    // `RemoteRegistryContext::load` also reports a malformed manifest and an
    // unparseable project config, and answering either of those with a success
    // would hide a real configuration error behind a reap.
    let context = match RemoteRegistryContext::load(repository) {
        Ok(context) => context,
        Err(refusal) => {
            return hosted_only_remote_or(cli, output, &command, modal, refusal, cancellation)
                .await;
        }
    };
    let targets = match context.targets() {
        Ok(targets) => targets,
        Err(refusal) => {
            return hosted_only_remote_or(cli, output, &command, modal, refusal, cancellation)
                .await;
        }
    };
    let paths = factory.paths(&context);
    let provider = match factory.provider(&context) {
        Ok(provider) => provider,
        Err(refusal) => {
            // Issue #252: a Xata credential absent *by name* is a posture, not
            // a failure. With a Modal credential resolvable, the Modal half of
            // each surface carries the command on its own and the Xata half is
            // reported skipped by the variables that would have reached it —
            // exit 0. A posture carrying neither credential refuses with the
            // same code and the same exit status it always did, and the
            // machine-wide backstop still runs before that refusal.
            //
            // A credential that is present and will not load is a failure, not
            // an absent registry, and is still raised as itself: nothing below
            // widens to cover it.
            let names_the_absent_key =
                refusal.code == crate::remote_credentials::XATA_API_KEY_MISSING;
            let StackCommand::Prune(args) = &command else {
                if names_the_absent_key && modal {
                    return crate::stack::dispatch_modal_only_remote_list(
                        output,
                        &paths,
                        &refusal,
                        crate::remote_credentials::SkippedProvider::xata(),
                    );
                }
                return Err(refusal);
            };
            if names_the_absent_key && modal {
                return crate::stack::dispatch_hosted_only_prune(
                    cli,
                    output,
                    &paths,
                    args.older_than.as_deref(),
                    crate::stack::SkippedXataHalf {
                        refusal,
                        skipped: crate::remote_credentials::SkippedProvider::xata(),
                        unenumerable: crate::stack::UnenumerableTree::Report,
                    },
                    cancellation,
                )
                .await;
            }
            // Neither surface is reachable, so the command refuses either way.
            // The machine-wide backstop still runs first: refusing before it
            // ran is the regression the 2026-08-30 audit filed, and there is no
            // other provider here to defer the reap to.
            if !crate::stack::machine_has_hosted_records(&paths) {
                return Err(refusal);
            }
            return crate::stack::reap_hosted_before_refusal(
                cli,
                output,
                &paths,
                args.older_than.as_deref(),
                refusal,
                cancellation,
            )
            .await;
        }
    };
    crate::stack::dispatch_remote(
        cli,
        output,
        command,
        cancellation,
        crate::stack::RemoteStackDependencies {
            project_id: context.project_id(),
            repository: context.repository(),
            paths: &paths,
            provider: provider.as_ref(),
            stamp_runner: factory.stamp_runner(),
            targets,
            modal,
        },
    )
    .await
}

/// Run the hosted half of `stack prune` when the Xata registry is not
/// configured here, or re-raise the refusal that got us here.
///
/// The hosted TTL reap is machine-wide: which workspace the operator happens to
/// be standing in has nothing to do with which sandboxes this laptop is being
/// billed for. Refusing the whole command because *this* manifest carries no
/// `state.postgres.branch` would leave a billed sandbox with no reaper at all,
/// which is the one thing ADR 0001 §9 exists to prevent.
///
/// `stack list --remote` answers the same way and for the same reason: the
/// hosted listing reads this machine's own records, so a checkout that
/// configures no Xata registry is no reason to withhold it. Both carry the
/// refusal that got them here as `xata_unavailable`, so a real configuration
/// error is still reported rather than buried under a success.
///
/// The prune runs whether or not this machine holds a hosted record: an empty
/// machine reaps nothing and says so at exit 0, which is what the listing
/// already answers on a clean machine (issue #276). Conditioning the reap on a
/// record already being there was what made the two surfaces answer one posture
/// differently. The fail-closed half is unchanged — a state tree that could not
/// be *walked* is not an empty one, and a pass that inspected nothing is no
/// substitute for the Xata refusal.
///
/// The Modal credential is the one axis on which the two still differ, by
/// design. Without it the listing has nothing to show and refuses, while the
/// prune reaps anyway: ADR 0001 §9's whole point is that a hosted-only
/// workspace must reach the machine-wide backstop, and a sandbox billing right
/// now has no other reaper here. Withholding a listing costs nothing; skipping
/// the reap costs money.
async fn hosted_only_remote_or(
    cli: &Cli,
    output: &Output,
    command: &StackCommand,
    modal: bool,
    refusal: RepoboxError,
    cancellation: &OperationCancellation,
) -> Result<()> {
    if !xata_registry_absent(&refusal.code) {
        return Err(refusal);
    }
    let Ok(paths) = RepoboxPaths::discover() else {
        return Err(refusal);
    };
    // Issue #252's per-provider rule reaches the configuration gate too: the
    // hosted listing is machine-wide, reads local records only, and needs
    // neither a Xata registry nor a Modal control-plane call. Refusing it
    // because *this* checkout configures no registry would leave a
    // Modal-authenticated operator unable to see what this machine is billing
    // for — the same shape the prune half already answers. The refusal that got
    // us here still travels on the envelope as `xata_unavailable`, so a
    // configuration error is reported rather than buried.
    if matches!(command, StackCommand::List(args) if args.remote) {
        if !modal {
            return Err(refusal);
        }
        let skipped = crate::remote_credentials::SkippedProvider::xata_unavailable(&refusal.code);
        return crate::stack::dispatch_modal_only_remote_list(output, &paths, &refusal, skipped);
    }
    let StackCommand::Prune(args) = command else {
        return Err(refusal);
    };
    // Issue #276: a machine holding no hosted record is a *complete* answer to
    // what this pass has to reap — nothing is billing — and it is the same
    // answer the listing already gives at exit 0 on a clean machine. Requiring
    // a record to be there left the two surfaces disagreeing about one posture:
    // the pin-bump lane ran both, and the listing reported the hosted surface
    // plus a skipped Xata half while the prune exited 3 and reaped nothing.
    //
    // The fail-closed half of that guard stands, decided by the reap's own walk
    // rather than by a second one: a tree that could not be enumerated is not
    // an empty tree, and a pass that inspected nothing has nothing to report in
    // place of the Xata refusal.
    let skipped = crate::remote_credentials::SkippedProvider::xata_unavailable(&refusal.code);
    crate::stack::dispatch_hosted_only_prune(
        cli,
        output,
        &paths,
        args.older_than.as_deref(),
        crate::stack::SkippedXataHalf {
            refusal,
            skipped,
            unenumerable: crate::stack::UnenumerableTree::Refuse,
        },
        cancellation,
    )
    .await
}

/// Whether a refusal means *no Xata registry is configured here*, as opposed to
/// *a configured one could not be read*.
///
/// Only an absent registry may be answered with a hosted-only prune, because
/// only then is there nothing the operator needs to fix. The distinction cannot
/// be made by where the refusal was raised: `RemoteRegistryContext::load` is one
/// call site that reports all of "no `.repobox.yml`" (`config_not_found`), "the
/// manifest declares no `state.postgres.branch`"
/// (`workspace_branch_xata_invalid`), *and* "the manifest is malformed"
/// (`workspace_manifest_invalid`) or "the project config would not parse". The
/// last two are errors an operator has to see; reporting a success with a note
/// would bury them under a reap that has nothing to do with them.
///
/// `workspace_branch_xata_invalid` is safe to treat as absence here because a
/// descriptor that is *present and wrong* fails earlier, inside
/// `WorkspaceConfig::load`, as `workspace_manifest_invalid` — the only way this
/// code reaches this decision is the missing-descriptor branch.
fn xata_registry_absent(code: &str) -> bool {
    matches!(
        code,
        "config_not_found" | "workspace_branch_xata_invalid" | "provider_operation_unsupported"
    )
}

fn confirm_workspace_branch(cli: &Cli) -> Result<()> {
    confirm(cli, "Create or resume the isolated Xata workspace branch?").map_err(|error| {
        if matches!(
            error.code.as_str(),
            "confirmation_required" | "operation_canceled"
        ) {
            StackErrorCode::WorkspaceBranchConfirmationRequired
                .error("workspace branch creation was not approved")
        } else {
            error
        }
    })
}

async fn maybe_update_notice(cli: &Cli, output: &Output) {
    if output.json()
        || cli.dry_run
        || matches!(cli.command.as_ref(), Some(Command::Update(_)))
        || std::env::var_os("REPOBOX_NO_UPDATE_CHECK").is_some()
        || std::env::var_os("CI").is_some()
    {
        return;
    }
    let Ok(paths) = RepoboxPaths::discover() else {
        return;
    };
    let cache = paths.cache_dir.join("update-check.json");
    if let Ok(contents) = fs::read_to_string(&cache)
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents)
        && let Some(checked_at) = value["checked_at"].as_str()
        && let Ok(checked_at) = checked_at.parse::<chrono::DateTime<chrono::Utc>>()
        && Utc::now().signed_duration_since(checked_at) < chrono::Duration::hours(24)
    {
        if let Some(latest) = value["latest"].as_str()
            && latest.trim_start_matches('v') != env!("CARGO_PKG_VERSION")
        {
            output.progress(&format!(
                "update available: {latest}; run `repobox update` for the upgrade command"
            ));
        }
        return;
    }

    let release = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()
        .map(|client| {
            client
                .get("https://api.github.com/repos/abhirupghosh/repobox/releases/latest")
                .header(reqwest::header::USER_AGENT, "repobox-update-check")
                .send()
        });
    let latest = match release {
        Some(request) => match request.await {
            Ok(response) if response.status().is_success() => response
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(|value| value["tag_name"].as_str().map(str::to_owned)),
            _ => None,
        },
        None => None,
    };
    let value = serde_json::json!({"checked_at": Utc::now(), "latest": latest});
    if RepoboxPaths::ensure_parent(&cache).is_ok() {
        let _ = fs::write(&cache, value.to_string());
    }
    if let Some(latest) = value["latest"].as_str()
        && latest.trim_start_matches('v') != env!("CARGO_PKG_VERSION")
    {
        output.progress(&format!(
            "update available: {latest}; run `repobox update` for the upgrade command"
        ));
    }
}

async fn stop_project(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    selector: &crate::cli::EnvironmentSelector,
) -> Result<()> {
    let context = ProjectContext::load(repository)?;
    let environment = context.environment(selector.environment.as_deref()).await?;
    if !matches!(context.config.runtime, RuntimeConfig::Compose { .. }) {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "native_runtime_stop_unsupported",
            "Repobox cannot stop a detached native process because it does not manage one",
        ));
    }
    if cli.dry_run {
        return output.data(
            "stop",
            &serde_json::json!({"environment": environment, "executed": false}),
        );
    }
    let runtime = compose_runtime(&context, &environment, &BTreeMap::new()).await?;
    if output.json() {
        runtime.stop_quiet().await?;
    } else {
        runtime.stop().await?;
    }
    output.mutation(
        "stop",
        &serde_json::json!({"environment": environment, "stopped": true}),
        &format!("stopped `{environment}`"),
        Some(format!(
            "repobox run --environment {environment} --detach --yes"
        )),
        None,
    )
}

async fn init(cli: &Cli, output: &Output, repository: &Path, args: &InitArgs) -> Result<()> {
    if args.workspace {
        return init_workspace(cli, output, repository, args).await;
    }
    let organization = if let Some(organization) = &args.organization {
        organization.clone()
    } else {
        let paths = RepoboxPaths::discover()?;
        let store = CredentialStore::new(paths.credentials_file());
        let (credentials, _) = store.provider_credentials()?;
        let provider = PlanetScaleClient::new(credentials)?;
        let organizations = provider
            .list_organizations()
            .await?
            .into_iter()
            .map(|organization| organization.name)
            .collect::<Vec<_>>();
        let detection = initialize::detect(repository).await?;
        if cli.no_input {
            if organizations.len() == 1 {
                organizations[0].clone()
            } else {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "organization_required",
                    "--organization is required in non-interactive mode",
                ));
            }
        } else {
            crate::tui::select_organization(&organizations, &detection).await?
        }
    };
    let result = initialize::initialize(repository, args, organization, cli.dry_run).await?;
    let message = format!(
        "configured {} with {} database service(s){}",
        result.config_path.display(),
        result.services.len(),
        if cli.dry_run { " (dry run)" } else { "" }
    );
    if cli.dry_run {
        output.human_or_data("init", &result, &message)
    } else {
        output.mutation(
            "init",
            &result,
            &message,
            None,
            Some(
                "initialization updates both project config and managed agent-guide blocks; no atomic inverse is available"
                    .to_owned(),
            ),
        )
    }
}

async fn init_workspace(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    args: &InitArgs,
) -> Result<()> {
    let result = initialize::initialize_workspace(repository, args, cli.dry_run).await?;
    let message = format!(
        "configured {}{}",
        result.config_path.display(),
        if cli.dry_run { " (dry run)" } else { "" }
    );
    if cli.dry_run {
        output.human_or_data("init", &result, &message)
    } else {
        output.mutation(
            "init",
            &result,
            &message,
            None,
            Some(
                "workspace init writes a committed manifest; no atomic inverse is available"
                    .to_owned(),
            ),
        )
    }
}

async fn run_project(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    args: &crate::cli::RunArgs,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let mut context = match ProjectContext::load(repository) {
        Ok(context) => context,
        Err(error)
            if error.code == "config_not_found"
                && !cli.no_input
                && io::stdin().is_terminal()
                && io::stderr().is_terminal() =>
        {
            let defaults = InitArgs {
                runtime: InitRuntime::Auto,
                organization: None,
                database: vec![],
                data: BootstrapChoice::Empty,
                force: false,
                workspace: false,
                command: vec![],
            };
            init(cli, output, repository, &defaults).await?;
            ProjectContext::load(repository)?
        }
        Err(error) => return Err(error),
    };
    let environment = context
        .environment(args.environment.environment.as_deref())
        .await?;
    let credentials = credential_store(&context.paths);
    let project_state_store = state_store(&context.config, &context.paths);
    let existing = project_state_store.load(context.config.project.id)?;
    guard_run_against_unresolved_mutation(
        &job_store(&context.config, &context.paths),
        context.config.project.id,
        &environment,
    )?;
    let ready = existing
        .environments
        .get(&environment)
        .is_some_and(|record| record.status == EnvironmentStatus::Ready);
    let options = ProvisionOptions {
        create_backup: args.create_backup,
        wait_for_backup: args.wait,
        selected_services: BTreeSet::new(),
    };
    if cli.dry_run {
        let provider = planning_provider(&context.config)?;
        let manager = EnvironmentManager::new(
            &context.config,
            &context.repository,
            &*provider,
            &credentials,
            project_state_store,
            job_store(&context.config, &context.paths),
            output,
        );
        return output.data("run", &manager.create_plan(&environment, &options)?);
    }
    if !ready {
        confirm(
            cli,
            &format!("Create billable, isolated PlanetScale data for environment `{environment}`?"),
        )?;
        let provider = provider(&context.config, &credentials)?;
        let mut manager = EnvironmentManager::new(
            &context.config,
            &context.repository,
            &*provider,
            &credentials,
            project_state_store,
            job_store(&context.config, &context.paths),
            output,
        )
        .with_cancellation(cancellation.clone());
        manager.ensure(&environment, &options).await?;
    }
    // Reload after provisioning so runtime receives the durable binding.
    context.config = RepoboxConfig::load(&context.config_path)?;
    let state = state_store(&context.config, &context.paths).load(context.config.project.id)?;
    let record = state_for_environment(&state, &environment)?;
    let verification_provider = provider(&context.config, &credentials)?;
    let variables = crate::environment::verified_environment_variables(
        &context.config,
        &context.repository,
        &*verification_provider,
        record,
        &credentials,
        cancellation,
    )
    .await?;
    match &context.config.runtime {
        RuntimeConfig::Compose { .. } => {
            let runtime = compose_runtime(&context, &environment, &variables).await?;
            if args.detach {
                if output.json() {
                    runtime.start_quiet(&variables).await?;
                } else {
                    runtime.start(&variables, true).await?;
                }
                let data = serde_json::json!({
                    "environment": environment,
                    "detached": true,
                    "runtime": "compose",
                });
                let undo = Some(format!("repobox stop --environment {environment}"));
                if output.json() {
                    output.stream_mutation(&data, undo, None)
                } else {
                    output.mutation(
                        "run",
                        &data,
                        &format!("started `{environment}` in the background"),
                        undo,
                        None,
                    )
                }
            } else if output.json() {
                run_compose_json(output, &runtime, &variables, &environment, cancellation).await
            } else if args.no_tui || !io::stderr().is_terminal() {
                run_compose_plain(output, &runtime, &variables, &environment, cancellation).await
            } else {
                runtime.start(&variables, true).await?;
                let dashboard_result =
                    dashboard(&runtime, &context, &environment, &variables, cancellation).await;
                let stop_result = runtime.stop().await;
                finish_compose_shutdown(dashboard_result, stop_result, cancellation, &environment)
            }
        }
        RuntimeConfig::Native { native } => {
            if args.detach {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "native_detach_unsupported",
                    "--detach is not supported for native runtimes in v0.1",
                )
                .with_suggestion(
                    "Run without --detach, or configure Docker Compose for managed background services.",
                ));
            }
            let runtime = NativeRuntime::new(
                environment.clone(),
                native,
                &context.repository,
                output.json(),
            )?;
            runtime.start(&variables, false).await?;
            if output.json() {
                output.stream(
                    "runtime_started",
                    &serde_json::json!({"environment": environment, "runtime": "native"}),
                )?;
                let stream = runtime
                    .take_log_stream(&RuntimeLogOptions {
                        service: None,
                        follow: true,
                        tail: 200,
                    })
                    .await?;
                stream_log_child(
                    output,
                    stream,
                    LogStreamOptions {
                        interruptible: true,
                        redactor: runtime_redactor(&variables),
                        cancellation: Some(cancellation.clone()),
                        output_lock: None,
                    },
                )
                .await?;
                return output.stream(
                    "runtime_stopped",
                    &serde_json::json!({"environment": environment, "runtime": "native"}),
                );
            }
            runtime.wait_for_exit(cancellation).await
        }
    }
}

async fn dashboard(
    runtime: &ComposeRuntime,
    context: &ProjectContext,
    environment: &str,
    variables: &BTreeMap<String, String>,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let redactor = runtime_redactor(variables);
    let mut stream = runtime
        .take_log_stream(&RuntimeLogOptions {
            service: None,
            follow: true,
            tail: 200,
        })
        .await?;
    let stdout = stream.take_stdout().expect("logs stdout is piped");
    let stderr = stream.take_stderr().expect("logs stderr is piped");
    let (sender, receiver) = mpsc::channel(2_000);
    let stdout_sender = sender.clone();
    let stdout_redactor = redactor.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let (service, line) = parse_compose_log(&stdout_redactor.redact(&line));
            if stdout_sender
                .send(DashboardEvent::Log { service, line })
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let stderr_sender = sender.clone();
    let diagnostic_service = stream.diagnostic_service;
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if stderr_sender
                .send(DashboardEvent::Log {
                    service: diagnostic_service.to_owned(),
                    line: redactor.redact(&line),
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let exit_sender = sender;
    tokio::spawn(async move {
        let code = stream.wait().await.ok().and_then(|status| status.code());
        let _ = exit_sender
            .send(DashboardEvent::ProcessExited { code })
            .await;
    });
    let services = runtime
        .status()
        .await?
        .services
        .into_iter()
        .map(|service| service.name)
        .collect();
    let dashboard = crate::tui::run_dashboard(
        DashboardOptions {
            project: context.config.project.name.clone(),
            environment: environment.to_owned(),
            services,
        },
        receiver,
    );
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Ok(()),
        result = dashboard => result,
    }
}

async fn run_compose_json(
    output: &Output,
    runtime: &ComposeRuntime,
    variables: &BTreeMap<String, String>,
    environment: &str,
    cancellation: &OperationCancellation,
) -> Result<()> {
    runtime.start_quiet(variables).await?;
    output.stream(
        "runtime_started",
        &serde_json::json!({"environment": environment, "runtime": "compose"}),
    )?;
    let stream = runtime
        .take_log_stream(&RuntimeLogOptions {
            service: None,
            follow: true,
            tail: 200,
        })
        .await?;
    let logs_result = stream_log_child(
        output,
        stream,
        LogStreamOptions {
            interruptible: true,
            redactor: runtime_redactor(variables),
            cancellation: Some(cancellation.clone()),
            output_lock: None,
        },
    )
    .await;
    let stop_result = runtime.stop_quiet().await;
    if stop_result.is_ok() {
        output.stream(
            "runtime_stopped",
            &serde_json::json!({"environment": environment, "runtime": "compose"}),
        )?;
    }
    finish_compose_shutdown(logs_result, stop_result, cancellation, environment)
}

async fn run_compose_plain(
    output: &Output,
    runtime: &ComposeRuntime,
    variables: &BTreeMap<String, String>,
    environment: &str,
    cancellation: &OperationCancellation,
) -> Result<()> {
    runtime.start(variables, true).await?;
    let stream = runtime
        .take_log_stream(&RuntimeLogOptions {
            service: None,
            follow: true,
            tail: 200,
        })
        .await?;
    let logs_result = stream_log_child(
        output,
        stream,
        LogStreamOptions {
            interruptible: true,
            redactor: runtime_redactor(variables),
            cancellation: Some(cancellation.clone()),
            output_lock: None,
        },
    )
    .await;
    let stop_result = runtime.stop().await;
    finish_compose_shutdown(logs_result, stop_result, cancellation, environment)
}

fn finish_compose_shutdown(
    run_result: Result<()>,
    stop_result: Result<()>,
    cancellation: &OperationCancellation,
    environment: &str,
) -> Result<()> {
    match stop_result {
        Ok(()) => run_result,
        Err(stop_error) if cancellation.is_cancelled() => {
            let request_id = stop_error.request_id.clone();
            let mut error = RepoboxError::new(
                ErrorKind::Runtime,
                "operation_interrupted_cleanup_incomplete",
                format!(
                    "operation interrupted, but stopping Docker Compose for environment `{environment}` failed; Compose services may remain running ({}: {})",
                    stop_error.code, stop_error.message
                ),
            )
            .with_suggestion(format!(
                "Inspect `docker compose ps` and stop the services for `{environment}` before running Repobox again."
            ));
            if let Some(request_id) = request_id {
                error = error.with_request_id(request_id);
            }
            Err(error)
        }
        Err(stop_error) => Err(stop_error),
    }
}

async fn status(output: &Output, repository: &Path, explicit: Option<&str>) -> Result<()> {
    let context = ProjectContext::load(repository)?;
    let environment = context.environment(explicit).await?;
    let state = state_store(&context.config, &context.paths).load(context.config.project.id)?;
    let environment_state = state.environments.get(&environment).cloned();
    let merged = crate::git::merged_branches(
        &context.repository,
        &context.config.project.git.base_branch,
        false,
    )
    .await
    .unwrap_or_default();
    let cleanup_suggestions = merged
        .into_iter()
        .filter(|branch| state.environments.contains_key(branch))
        .collect::<Vec<_>>();
    let runtime = match &context.config.runtime {
        RuntimeConfig::Compose { .. } => {
            let values = BTreeMap::new();
            let runtime = compose_runtime(&context, &environment, &values).await?;
            Some(runtime.status().await?)
        }
        RuntimeConfig::Native { .. } => None,
    };
    let data = serde_json::json!({
        "project": context.config.project,
        "environment": environment,
        "data": environment_state,
        "runtime": runtime,
        "cleanup_suggestions": cleanup_suggestions,
    });
    output.human_or_data(
        "status",
        &data,
        &format!(
            "{}  data={}  runtime={}",
            data["environment"].as_str().unwrap_or("unknown"),
            data["data"]["status"].as_str().unwrap_or("absent"),
            data["runtime"]["running"].as_bool().unwrap_or(false)
        ),
    )
}

async fn logs(
    output: &Output,
    repository: &Path,
    environment_name: Option<&str>,
    service: Option<&str>,
    follow: bool,
    tail: usize,
) -> Result<()> {
    let context = ProjectContext::load(repository)?;
    let environment = context.environment(environment_name).await?;
    let variables = available_runtime_variables(&context, &environment)?;
    let runtime = compose_runtime(&context, &environment, &BTreeMap::new()).await?;
    let stream = runtime
        .take_log_stream(&RuntimeLogOptions {
            service: service.map(str::to_owned),
            follow,
            tail,
        })
        .await?;
    stream_log_child(
        output,
        stream,
        LogStreamOptions {
            interruptible: follow,
            redactor: runtime_redactor(&variables),
            cancellation: None,
            output_lock: None,
        },
    )
    .await
}

struct LogStreamOptions {
    interruptible: bool,
    redactor: repobox_core::redaction::SecretRedactor,
    cancellation: Option<OperationCancellation>,
    output_lock: Option<std::sync::Arc<std::sync::Mutex<()>>>,
}

enum LogStreamFinish {
    Interrupted,
    Completed(std::process::ExitStatus),
}

async fn stream_log_child(
    output: &Output,
    stream: RuntimeLogStream,
    options: LogStreamOptions,
) -> Result<()> {
    let failure_code = stream.failure_code;
    let process_label = stream.process_label;
    match finish_log_stream(output, stream, options).await? {
        LogStreamFinish::Interrupted => Ok(()),
        LogStreamFinish::Completed(status) if status.success() => Ok(()),
        LogStreamFinish::Completed(status) => Err(RepoboxError::new(
            ErrorKind::Runtime,
            failure_code,
            format!("{process_label} exited with {status}"),
        )),
    }
}

async fn finish_log_stream(
    output: &Output,
    mut stream: RuntimeLogStream,
    options: LogStreamOptions,
) -> Result<LogStreamFinish> {
    let stdout = stream.take_stdout().expect("logs stdout is piped");
    let stderr = stream.take_stderr().expect("logs stderr is piped");
    let (sender, mut receiver) = mpsc::unbounded_channel::<(bool, String)>();
    let stdout_sender = sender.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if stdout_sender.send((false, line)).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if sender.send((true, line)).is_err() {
                break;
            }
        }
    });

    let mut interrupted = false;
    loop {
        let item = if options.interruptible {
            tokio::select! {
                value = receiver.recv() => value,
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    interrupted = true;
                    None
                }
                () = cancellation_requested(options.cancellation.as_ref()) => {
                    interrupted = true;
                    None
                }
            }
        } else {
            receiver.recv().await
        };
        let Some((is_stderr, line)) = item else {
            break;
        };
        let line = redact_runtime_log_line(&options.redactor, &line);
        if output.json() {
            let (service, line) = if is_stderr {
                (stream.diagnostic_service.to_owned(), line)
            } else if stream.compose_format {
                parse_compose_log(&line)
            } else {
                ("native".to_owned(), line)
            };
            let _output_guard = options.output_lock.as_ref().map(|lock| {
                lock.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            output.stream(
                "log",
                &serde_json::json!({
                    "service": service,
                    "stream": if is_stderr { "stderr" } else { "stdout" },
                    "line": line,
                }),
            )?;
        } else if is_stderr {
            eprintln!("{line}");
        } else {
            let (_, line) = parse_compose_log(&line);
            println!("{line}");
        }
    }

    let (status, forced) = if interrupted {
        stream.stop_interrupted(InterruptDelivery::FORWARD).await?
    } else {
        (stream.wait().await?, false)
    };
    if forced {
        return Err(native_runtime_forced_cleanup_incomplete(stream.control()));
    }
    if interrupted {
        Ok(LogStreamFinish::Interrupted)
    } else {
        Ok(LogStreamFinish::Completed(status))
    }
}

/// Redact a child-process log line before either the human or JSONL renderer
/// can observe it. Keeping this boundary shared prevents output mode from
/// becoming a secret-handling bypass.
pub(crate) fn redact_runtime_log_line(
    redactor: &repobox_core::redaction::SecretRedactor,
    line: &str,
) -> String {
    redactor.redact(line)
}

async fn auth(cli: &Cli, output: &Output, repository: &Path, command: AuthCommand) -> Result<()> {
    let paths = RepoboxPaths::discover()?;
    let store = CredentialStore::new(paths.credentials_file());
    match command {
        AuthCommand::Login(args) => auth_login(cli, output, &store, &args).await,
        AuthCommand::Status => {
            let context = match ProjectContext::load(repository) {
                Ok(context) => Some(context),
                Err(error) if error.code == "config_not_found" => None,
                Err(error) => return Err(error),
            };
            let provider_name = context
                .as_ref()
                .and_then(|context| configured_remote(&context.config))
                .map_or("planetscale", RemoteServiceConfig::provider_name);
            let status = if provider_name == "xata" {
                store.xata_status()?
            } else {
                store.status()?
            };
            if !status.configured {
                let suggestion = if provider_name == "xata" {
                    "Set REPOBOX_XATA_API_KEY or XATA_API_KEY, then retry `repobox auth status`."
                } else {
                    "Run `repobox auth login`, or set both PLANETSCALE_SERVICE_TOKEN_ID and PLANETSCALE_SERVICE_TOKEN."
                };
                return Err(RepoboxError::new(
                    ErrorKind::Authentication,
                    "authentication_invalid",
                    format!("{provider_name} credentials are not configured"),
                )
                .with_suggestion(suggestion));
            }
            if let Some(context) = &context {
                provider(&context.config, &store)?.validate_auth().await?;
            } else {
                let (credentials, _) = store.provider_credentials()?;
                PlanetScaleClient::new(credentials)?.validate_auth().await?;
            }
            let credential_label = status.method.map_or("provider", |method| match method {
                crate::credentials::CredentialMethod::BrowserOauth => "browser OAuth",
                crate::credentials::CredentialMethod::ServiceToken => "service-token",
            });
            let human =
                format!("{provider_name} {credential_label} credentials are configured and valid");
            output.human_or_data(
                "auth status",
                &serde_json::json!({"provider": provider_name, "credentials": status, "valid": true}),
                &human,
            )
        }
        AuthCommand::Logout => {
            confirm(cli, "Remove locally stored PlanetScale credentials?")?;
            let stored = store.stored_provider_credentials()?;
            let method = stored.as_ref().map(|(credentials, _)| credentials.method());
            let revoke_required = matches!(
                stored.as_ref(),
                Some((PlanetScaleCredentials::AccessToken { .. }, _))
            );
            let mut revoked = false;
            if !cli.dry_run {
                if let Some((PlanetScaleCredentials::AccessToken { token }, _)) = &stored {
                    PlanetScaleDeviceAuth::new()?.revoke(token).await?;
                    revoked = true;
                }
                store.remove_provider()?;
            }
            let environment_override_active = std::env::var_os("PLANETSCALE_SERVICE_TOKEN_ID")
                .is_some()
                || std::env::var_os("PLANETSCALE_SERVICE_TOKEN").is_some();
            let data = serde_json::json!({
                "removed": !cli.dry_run && stored.is_some(),
                "revoke_required": revoke_required,
                "revoked": revoked,
                "method": method,
                "environment_override_active": environment_override_active,
            });
            if cli.dry_run {
                output.human_or_data(
                    "auth logout",
                    &data,
                    "would remove stored PlanetScale credentials",
                )
            } else {
                let human = if stored.is_some() {
                    "removed stored PlanetScale credentials"
                } else {
                    "no stored PlanetScale credentials were present"
                };
                output.mutation(
                    "auth logout",
                    &data,
                    human,
                    None,
                    Some("removed secrets cannot be reconstructed by Repobox".to_owned()),
                )
            }
        }
    }
}

async fn auth_login(
    cli: &Cli,
    output: &Output,
    store: &CredentialStore,
    args: &crate::cli::AuthLoginArgs,
) -> Result<()> {
    let service_token_requested = args.token_id.is_some()
        || std::env::var_os("PLANETSCALE_SERVICE_TOKEN_ID").is_some()
        || std::env::var_os("PLANETSCALE_SERVICE_TOKEN").is_some();
    if service_token_requested {
        service_token_login(cli, output, store, args).await
    } else {
        device_login(cli, output, store, args).await
    }
}

async fn service_token_login(
    cli: &Cli,
    output: &Output,
    store: &CredentialStore,
    args: &crate::cli::AuthLoginArgs,
) -> Result<()> {
    let token_id = match &args.token_id {
        Some(value) if !value.is_empty() => value.clone(),
        _ if !cli.no_input && io::stdin().is_terminal() => {
            eprint!("PlanetScale service token ID: ");
            io::stderr().flush()?;
            let mut value = String::new();
            io::stdin().read_line(&mut value)?;
            value.trim().to_owned()
        }
        _ => return Err(authentication_input_required()),
    };
    let token = match std::env::var("PLANETSCALE_SERVICE_TOKEN") {
        Ok(value) if !value.is_empty() => value,
        _ if !cli.no_input && io::stdin().is_terminal() => {
            rpassword::prompt_password("PlanetScale service token: ")?
        }
        _ => return Err(authentication_input_required()),
    };
    finish_auth_login(
        cli,
        output,
        store,
        PlanetScaleCredentials::service_token(token_id, token),
        false,
    )
    .await
}

#[derive(Serialize)]
struct AuthPending<'a> {
    status: &'static str,
    method: &'static str,
    verification_url: &'a str,
    user_code: &'a str,
    browser_opened: bool,
    expires_in_seconds: u64,
}

async fn device_login(
    cli: &Cli,
    output: &Output,
    store: &CredentialStore,
    args: &crate::cli::AuthLoginArgs,
) -> Result<()> {
    if !output.json() && (!io::stdin().is_terminal() || !io::stderr().is_terminal()) {
        return Err(RepoboxError::new(
            ErrorKind::Authentication,
            "interactive_shell_required",
            "browser login requires an interactive terminal in human output mode",
        )
        .with_suggestion(
            "Use `repobox auth login --json --no-input` for a machine-readable device flow, or set service-token environment variables.",
        ));
    }
    let authenticator = PlanetScaleDeviceAuth::new()?;
    let authorization = authenticator.start().await?;
    let browser_opened = !args.no_browser && open_browser(authorization.verification_url());
    let pending = AuthPending {
        status: "pending",
        method: "browser_oauth",
        verification_url: authorization.verification_url(),
        user_code: authorization.user_code(),
        browser_opened,
        expires_in_seconds: authorization.expires_in().as_secs(),
    };
    if output.json() {
        output.stream("auth_pending", &pending)?;
    } else {
        eprintln!(
            "\nPlanetScale confirmation code: {}",
            authorization.user_code()
        );
        if browser_opened {
            eprintln!(
                "Approve access in the browser, or open:\n{}\n",
                authorization.verification_url()
            );
        } else {
            eprintln!(
                "Open this URL to approve access:\n{}\n",
                authorization.verification_url()
            );
        }
        output.progress("Waiting for PlanetScale approval...");
    }
    let token = authenticator.wait_for_access_token(&authorization).await?;
    finish_auth_login(
        cli,
        output,
        store,
        PlanetScaleCredentials::AccessToken { token },
        true,
    )
    .await
}

async fn finish_auth_login(
    cli: &Cli,
    output: &Output,
    store: &CredentialStore,
    credentials: PlanetScaleCredentials,
    streamed: bool,
) -> Result<()> {
    PlanetScaleClient::new(credentials.clone())?
        .validate_auth()
        .await?;
    let mut revoked_after_validation = false;
    let source = if cli.dry_run {
        if let PlanetScaleCredentials::AccessToken { token } = &credentials {
            PlanetScaleDeviceAuth::new()?.revoke(token).await?;
            revoked_after_validation = true;
        }
        None
    } else {
        match store.store_provider(&credentials) {
            Ok(source) => Some(source),
            Err(storage_error) => {
                if let PlanetScaleCredentials::AccessToken { token } = &credentials {
                    return match PlanetScaleDeviceAuth::new()?.revoke(token).await {
                        Ok(()) => Err(storage_error.with_suggestion(
                            "The browser token was revoked. Fix OS keyring or config-directory permissions, then rerun `repobox auth login`.",
                        )),
                        Err(revoke_error) => Err(RepoboxError::new(
                            ErrorKind::Runtime,
                            "credential_store_and_token_revoke_failed",
                            format!(
                                "credential storage failed ({storage_error}); cleanup also failed ({revoke_error})"
                            ),
                        )
                        .with_suggestion(
                            "Revoke PlanetScale CLI authorization in PlanetScale account settings, fix local credential storage, then retry.",
                        )),
                    };
                }
                return Err(storage_error);
            }
        }
    };
    let data = serde_json::json!({
        "authenticated": true,
        "method": credentials.method(),
        "stored": !cli.dry_run,
        "source": source,
        "revoked_after_validation": revoked_after_validation,
    });
    if streamed && output.json() {
        return output.stream_mutation(
            &data,
            (!cli.dry_run).then(|| "repobox auth logout --yes".to_owned()),
            cli.dry_run
                .then(|| "dry-run authentication did not store credentials".to_owned()),
        );
    }
    if cli.dry_run {
        output.human_or_data(
            "auth login",
            &data,
            "credentials are valid; nothing stored (dry run)",
        )
    } else {
        output.mutation(
            "auth login",
            &data,
            "authenticated with PlanetScale",
            Some("repobox auth logout --yes".to_owned()),
            None,
        )
    }
}

async fn environment(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: EnvCommand,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let context = ProjectContext::load(repository)?;
    let credentials = credential_store(&context.paths);
    match command {
        EnvCommand::List => {
            let state =
                state_store(&context.config, &context.paths).load(context.config.project.id)?;
            output.data("env list", &state.environments)
        }
        EnvCommand::Create(args) => {
            let name = match args.name {
                Some(name) => name,
                None => context.environment(None).await?,
            };
            let options = ProvisionOptions {
                create_backup: args.create_backup,
                wait_for_backup: args.wait,
                selected_services: BTreeSet::new(),
            };
            if cli.dry_run {
                let provider = planning_provider(&context.config)?;
                let manager = EnvironmentManager::new(
                    &context.config,
                    &context.repository,
                    &*provider,
                    &credentials,
                    state_store(&context.config, &context.paths),
                    job_store(&context.config, &context.paths),
                    output,
                );
                return output.data("env create", &manager.create_plan(&name, &options)?);
            }
            let provider = provider(&context.config, &credentials)?;
            let mut manager = EnvironmentManager::new(
                &context.config,
                &context.repository,
                &*provider,
                &credentials,
                state_store(&context.config, &context.paths),
                job_store(&context.config, &context.paths),
                output,
            )
            .with_cancellation(cancellation.clone());
            confirm(
                cli,
                &format!("Create billable PlanetScale data for `{name}`?"),
            )?;
            let mutation = manager.ensure(&name, &options).await?;
            let undo = Some(format!("repobox env delete {name} --yes"));
            if output.json() {
                output.stream_mutation(&mutation, undo, None)
            } else {
                output.mutation(
                    "env create",
                    &mutation,
                    &format!("environment `{name}` is ready"),
                    undo,
                    None,
                )
            }
        }
        EnvCommand::Delete(args) => {
            confirm(
                cli,
                &format!(
                    "Permanently delete remote data environment `{}`?",
                    args.name
                ),
            )?;
            if cli.dry_run {
                let provider = planning_provider(&context.config)?;
                let manager = EnvironmentManager::new(
                    &context.config,
                    &context.repository,
                    &*provider,
                    &credentials,
                    state_store(&context.config, &context.paths),
                    job_store(&context.config, &context.paths),
                    output,
                );
                return output.data("env delete", &manager.delete_plan(&args.name)?);
            }
            let provider = provider(&context.config, &credentials)?;
            let mut manager = EnvironmentManager::new(
                &context.config,
                &context.repository,
                &*provider,
                &credentials,
                state_store(&context.config, &context.paths),
                job_store(&context.config, &context.paths),
                output,
            )
            .with_cancellation(cancellation.clone());
            let mutation = manager.delete(&args.name, args.keep_state).await?;
            output.mutation(
                "env delete",
                &mutation,
                &format!("deleted environment `{}`", args.name),
                None,
                Some("provider branch deletion is irreversible".to_owned()),
            )
        }
        EnvCommand::Prune(args) => {
            let merged = crate::git::merged_branches(
                &context.repository,
                &context.config.project.git.base_branch,
                args.fetch,
            )
            .await?;
            let state =
                state_store(&context.config, &context.paths).load(context.config.project.id)?;
            let targets = merged
                .into_iter()
                .filter(|branch| state.environments.contains_key(branch))
                .collect::<Vec<_>>();
            if targets.is_empty() {
                return output.human_or_data(
                    "env prune",
                    &serde_json::json!({"targets": [], "deleted": []}),
                    "no merged Repobox environments need pruning",
                );
            }
            confirm(
                cli,
                &format!(
                    "Delete remote data for merged branches: {}?",
                    targets.join(", ")
                ),
            )?;
            if cli.dry_run {
                return output.data("env prune", &serde_json::json!({"targets": targets}));
            }
            let provider = provider(&context.config, &credentials)?;
            let mut manager = EnvironmentManager::new(
                &context.config,
                &context.repository,
                &*provider,
                &credentials,
                state_store(&context.config, &context.paths),
                job_store(&context.config, &context.paths),
                output,
            )
            .with_cancellation(cancellation.clone());
            manager.delete_many(&targets).await?;
            output.mutation(
                "env prune",
                &serde_json::json!({"deleted": targets}),
                "pruned merged data environments",
                None,
                Some("provider branch deletion is irreversible".to_owned()),
            )
        }
    }
}

async fn service(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: ServiceCommand,
) -> Result<()> {
    match command {
        ServiceCommand::List(selector) => {
            let context = ProjectContext::load(repository)?;
            let environment = context.environment(selector.environment.as_deref()).await?;
            let state =
                state_store(&context.config, &context.paths).load(context.config.project.id)?;
            output.data(
                "service list",
                &serde_json::json!({
                    "configured": context.config.services,
                    "environment": state.environments.get(&environment),
                }),
            )
        }
        ServiceCommand::Status(target) => {
            let context = ProjectContext::load(repository)?;
            let environment = context
                .environment(target.environment.environment.as_deref())
                .await?;
            let runtime = compose_runtime(&context, &environment, &BTreeMap::new()).await?;
            let status = runtime.status().await?;
            let service = status
                .services
                .into_iter()
                .find(|service| service.name == target.service)
                .ok_or_else(|| {
                    RepoboxError::new(
                        ErrorKind::NotFound,
                        "service_not_found",
                        format!("running service `{}` was not found", target.service),
                    )
                })?;
            output.data("service status", &service)
        }
        ServiceCommand::Restart(target) => {
            if cli.dry_run {
                return output.data(
                    "service restart",
                    &serde_json::json!({"service": target.service, "executed": false}),
                );
            }
            let context = ProjectContext::load(repository)?;
            let environment = context
                .environment(target.environment.environment.as_deref())
                .await?;
            let runtime = compose_runtime(&context, &environment, &BTreeMap::new()).await?;
            if output.json() {
                runtime.restart_quiet(Some(&target.service)).await?;
            } else {
                runtime.restart(Some(&target.service)).await?;
            }
            output.mutation(
                "service restart",
                &serde_json::json!({"service": target.service, "restarted": true}),
                &format!("restarted `{}`", target.service),
                None,
                Some("a process restart has no meaningful inverse".to_owned()),
            )
        }
        ServiceCommand::Logs(args) => {
            logs(
                output,
                repository,
                None,
                Some(&args.service),
                args.follow,
                args.tail,
            )
            .await
        }
    }
}

async fn jobs(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: JobCommand,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let context = ProjectContext::load(repository)?;
    let store = job_store(&context.config, &context.paths);
    match command {
        JobCommand::List => output.data("job list", &store.list()?),
        JobCommand::View(target) => {
            let job = resolve_job(&store, &target.id)?;
            output.data("job view", &job)?;
            if target.exit_status && job.status != JobStatus::Succeeded {
                Err(RepoboxError::new(
                    ErrorKind::Runtime,
                    "job_not_succeeded",
                    format!("job {} is {:?}", job.id, job.status),
                )
                .with_suggestion(format!("Run `repobox job view {}` for details.", job.id)))
            } else {
                Ok(())
            }
        }
        JobCommand::Cancel(target) => {
            reject_symbolic_job_mutation(&target.id)?;
            let mut job = resolve_job(&store, &target.id)?;
            if job.status.terminal() {
                return Err(RepoboxError::new(
                    ErrorKind::Conflict,
                    "job_already_terminal",
                    format!("job {} is already {:?}", job.id, job.status),
                ));
            }
            confirm(cli, &format!("Cancel durable job {}?", job.id))?;
            if !cli.dry_run {
                job.status = JobStatus::Canceled;
                job.sequence += 1;
                job.updated_at = chrono::Utc::now();
                store.append(&job)?;
            }
            if cli.dry_run {
                output.data("job cancel", &job)
            } else {
                output.mutation(
                    "job cancel",
                    &job,
                    &format!("canceled job {}", job.id),
                    None,
                    Some("a canceled durable job cannot be resumed".to_owned()),
                )
            }
        }
        JobCommand::Resume(target) => {
            reject_symbolic_job_mutation(&target.id)?;
            let job = resolve_job(&store, &target.id)?;
            if job.status.terminal() {
                return Err(RepoboxError::new(
                    ErrorKind::Conflict,
                    "job_already_terminal",
                    format!("job {} is already {:?}", job.id, job.status),
                ));
            }
            let step_prefix = match job.kind {
                JobKind::EnvironmentCreate => "provision:",
                JobKind::EnvironmentPull => "refresh:",
                _ => {
                    return Err(RepoboxError::new(
                        ErrorKind::Conflict,
                        "job_resume_unsupported",
                        "this job kind cannot yet be resumed by the current command",
                    ));
                }
            };
            let selected_services = job
                .steps
                .iter()
                .filter_map(|step| step.name.strip_prefix(step_prefix).map(str::to_owned))
                .collect();
            let options = ProvisionOptions {
                create_backup: target.create_backup,
                wait_for_backup: target.wait,
                selected_services,
            };
            confirm(
                cli,
                &format!(
                    "Resume durable job {} for environment `{}`? This may create billable resources or replace environment data.",
                    job.id, job.environment
                ),
            )?;
            let credentials = credential_store(&context.paths);
            let provider = if cli.dry_run {
                planning_provider(&context.config)?
            } else {
                provider(&context.config, &credentials)?
            };
            let mut manager = EnvironmentManager::new(
                &context.config,
                &context.repository,
                &*provider,
                &credentials,
                state_store(&context.config, &context.paths),
                store,
                output,
            )
            .with_cancellation(cancellation.clone());
            match job.kind {
                JobKind::EnvironmentCreate => {
                    if cli.dry_run {
                        output.data(
                            "job resume",
                            &manager.create_plan(&job.environment, &options)?,
                        )
                    } else {
                        let mutation = manager
                            .resume_create(job.id, &job.environment, &options)
                            .await?;
                        let undo = Some(format!("repobox env delete {} --yes", job.environment));
                        if output.json() {
                            output.stream_mutation(&mutation, undo, None)
                        } else {
                            output.mutation(
                                "job resume",
                                &mutation,
                                &format!("resumed job {}", job.id),
                                undo,
                                None,
                            )
                        }
                    }
                }
                JobKind::EnvironmentPull => {
                    let mut restart = false;
                    if matches!(context.config.runtime, RuntimeConfig::Compose { .. })
                        && !cli.dry_run
                    {
                        let runtime =
                            compose_runtime(&context, &job.environment, &BTreeMap::new()).await?;
                        restart = runtime.status().await?.running;
                        if restart {
                            if output.json() {
                                runtime.stop_quiet().await?;
                            } else {
                                runtime.stop().await?;
                            }
                        }
                    }
                    if cli.dry_run {
                        output.data(
                            "job resume",
                            &manager.pull_plan(&job.environment, &options)?,
                        )
                    } else {
                        let mutation = manager
                            .resume_pull(job.id, &job.environment, &options)
                            .await?;
                        if restart {
                            let state = state_store(&context.config, &context.paths)
                                .load(context.config.project.id)?;
                            let variables = crate::environment::verified_environment_variables(
                                &context.config,
                                &context.repository,
                                &*provider,
                                state_for_environment(&state, &job.environment)?,
                                &credentials,
                                cancellation,
                            )
                            .await?;
                            let runtime =
                                compose_runtime(&context, &job.environment, &variables).await?;
                            if output.json() {
                                runtime.start_quiet(&variables).await?;
                            } else {
                                runtime.start(&variables, true).await?;
                            }
                        }
                        let reason =
                            Some("a forward-only data refresh cannot be undone".to_owned());
                        if output.json() {
                            output.stream_mutation(&mutation, None, reason)
                        } else {
                            output.mutation(
                                "job resume",
                                &mutation,
                                &format!("resumed job {}", job.id),
                                None,
                                reason,
                            )
                        }
                    }
                }
                _ => unreachable!("unsupported job kinds returned before manager setup"),
            }
        }
    }
}

async fn config(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: ConfigCommand,
) -> Result<()> {
    match command {
        ConfigCommand::Detect => {
            output.data("config detect", &initialize::detect(repository).await?)
        }
        ConfigCommand::View => {
            let context = ProjectContext::load(repository)?;
            output.data("config view", &context.config)
        }
        ConfigCommand::Schema(args) => {
            let schema = if args.workspace {
                WorkspaceConfig::json_schema()
            } else {
                RepoboxConfig::json_schema()
            };
            output.data("config schema", &schema)
        }
        ConfigCommand::Validate(args) => {
            let path = config_validate_path(repository, args.path)?;
            let version = if is_workspace_manifest_path(&path) {
                WorkspaceConfig::load(&path)?.version
            } else {
                RepoboxConfig::load(&path)?.version
            };
            output.human_or_data(
                "config validate",
                &serde_json::json!({"valid": true, "path": path, "version": version}),
                &format!("{} is valid", path.display()),
            )
        }
        ConfigCommand::Update(args) => {
            let context = ProjectContext::load(repository)?;
            let patch_input = match args.patch {
                Some(patch) => patch,
                None if !io::stdin().is_terminal() => {
                    let mut patch = String::new();
                    io::stdin().read_to_string(&mut patch)?;
                    patch
                }
                None if !cli.no_input => {
                    eprint!("JSON Merge Patch: ");
                    io::stderr().flush()?;
                    let mut patch = String::new();
                    io::stdin().read_line(&mut patch)?;
                    patch
                }
                None => {
                    return Err(RepoboxError::new(
                        ErrorKind::Usage,
                        "config_patch_required",
                        "config update requires --patch JSON or a JSON object on stdin",
                    )
                    .with_suggestion(
                        "Pipe a patch to `repobox config update --no-input`, or pass --patch JSON.",
                    ));
                }
            };
            if patch_input.trim().is_empty() {
                return Err(RepoboxError::new(
                    ErrorKind::Usage,
                    "config_patch_required",
                    "config update requires --patch JSON or a JSON object on stdin",
                )
                .with_suggestion(
                    "Pipe a patch to `repobox config update --no-input`, or pass --patch JSON.",
                ));
            }
            let patch: serde_json::Value = serde_json::from_str(&patch_input).map_err(|error| {
                RepoboxError::new(
                    ErrorKind::Usage,
                    "config_patch_invalid_json",
                    error.to_string(),
                )
            })?;
            let updated = context.config.apply_merge_patch(&patch)?;
            if !cli.dry_run {
                let temporary = context.config_path.with_extension("yml.repobox.tmp");
                fs::write(&temporary, updated.to_yaml()?)?;
                fs::rename(temporary, &context.config_path)?;
                crate::agent_guides::update(&context.repository, &updated, false)?;
            }
            if cli.dry_run {
                output.data("config update", &updated)
            } else {
                output.mutation(
                    "config update",
                    &updated,
                    "updated .repobox.yml",
                    None,
                    Some(
                        "the prior configuration is not retained; use version control to revert"
                            .to_owned(),
                    ),
                )
            }
        }
    }
}

fn config_validate_path(repository: &Path, explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(path) = workspace::discover(repository) {
        return Ok(path);
    }
    Ok(ProjectContext::load(repository)?.config_path)
}

fn is_workspace_manifest_path(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == WORKSPACE_FILE_NAME)
}

fn telemetry(cli: &Cli, output: &Output, command: TelemetryCommand) -> Result<()> {
    let paths = RepoboxPaths::discover()?;
    let path = paths.user_config();
    let current = read_telemetry(&path)?;
    match command {
        TelemetryCommand::Status => output.human_or_data(
            "telemetry status",
            &serde_json::json!({"enabled": current, "sending": false}),
            &format!(
                "telemetry preference: {}; v0.1 sends no events",
                if current { "enabled" } else { "disabled" }
            ),
        ),
        TelemetryCommand::Enable | TelemetryCommand::Disable => {
            let enabled = matches!(command, TelemetryCommand::Enable);
            if !cli.dry_run {
                RepoboxPaths::ensure_parent(&path)?;
                fs::write(&path, format!("telemetry:\n  enabled: {enabled}\n"))?;
            }
            let data = serde_json::json!({
                "enabled": enabled,
                "sending": false,
                "dry_run": cli.dry_run,
            });
            if cli.dry_run {
                output.human_or_data(
                    "telemetry update",
                    &data,
                    "would update telemetry preference; v0.1 sends no events",
                )
            } else {
                output.mutation(
                    "telemetry update",
                    &data,
                    "updated telemetry preference; v0.1 sends no events",
                    Some(if enabled {
                        "repobox telemetry disable".to_owned()
                    } else {
                        "repobox telemetry enable".to_owned()
                    }),
                    None,
                )
            }
        }
    }
}

async fn update(cli: &Cli, output: &Output, check_only: bool) -> Result<()> {
    #[derive(serde::Deserialize, Serialize)]
    struct Release {
        tag_name: String,
        html_url: String,
    }
    let response = reqwest::Client::new()
        .get("https://api.github.com/repos/abhirupghosh/repobox/releases/latest")
        .header(
            reqwest::header::USER_AGENT,
            concat!("repobox/", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .await
        .map_err(|error| {
            RepoboxError::new(ErrorKind::Runtime, "update_check_failed", error.to_string())
        })?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return output.human_or_data(
            "update",
            &serde_json::json!({"current": env!("CARGO_PKG_VERSION"), "latest": null}),
            "no published Repobox release exists yet",
        );
    }
    let release: Release = response
        .error_for_status()
        .map_err(|error| {
            RepoboxError::new(ErrorKind::Runtime, "update_check_failed", error.to_string())
        })?
        .json()
        .await
        .map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "update_response_invalid",
                error.to_string(),
            )
        })?;
    let current = env!("CARGO_PKG_VERSION");
    let available = release.tag_name.trim_start_matches('v') != current;
    if available && !check_only && !cli.dry_run {
        return Err(RepoboxError::new(
            ErrorKind::Conflict,
            "self_update_requires_installer",
            format!("{} is available", release.tag_name),
        )
        .with_suggestion("Upgrade with Homebrew or `cargo install repobox --locked`."));
    }
    output.human_or_data(
        "update",
        &serde_json::json!({
            "current": current,
            "latest": release.tag_name,
            "available": available,
            "url": release.html_url,
        }),
        if available {
            "a Repobox update is available"
        } else {
            "Repobox is current"
        },
    )
}

async fn doctor(output: &Output, repository: &Path, online: bool) -> Result<()> {
    let mut checks = vec![];
    for (name, program, args) in [
        ("git", "git", vec!["--version"]),
        ("docker", "docker", vec!["--version"]),
        ("docker_compose", "docker", vec!["compose", "version"]),
    ] {
        let result = TokioCommand::new(program).args(args).output().await;
        checks.push(serde_json::json!({
            "name": name,
            "ok": result.as_ref().is_ok_and(|output| output.status.success()),
            "detail": result.ok().map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        }));
    }
    let config = ProjectContext::load(repository);
    checks.push(serde_json::json!({
        "name": "configuration",
        "ok": config.is_ok(),
        "detail": config.as_ref().map(|context| context.config_path.display().to_string()).ok(),
    }));
    let credentials = credential_store(&RepoboxPaths::discover()?);
    let selected_provider = config
        .as_ref()
        .ok()
        .and_then(|context| configured_remote(&context.config))
        .map_or("planetscale", RemoteServiceConfig::provider_name);
    let credential_status = if selected_provider == "planetscale" {
        Some(credentials.status()?)
    } else {
        None
    };
    checks.push(serde_json::json!({
        "name": "planetscale_credentials",
        "ok": selected_provider != "planetscale" || credential_status.as_ref().is_some_and(|status| status.configured),
        "detail": credential_status,
    }));
    let xata_status = if selected_provider == "xata" {
        Some(credentials.xata_status()?)
    } else {
        None
    };
    checks.push(serde_json::json!({
        "name": "xata_credentials",
        "ok": selected_provider != "xata" || xata_status.as_ref().is_some_and(|status| status.configured),
        "detail": xata_status,
    }));
    if online
        && selected_provider == "planetscale"
        && credential_status
            .as_ref()
            .is_some_and(|status| status.configured)
    {
        let context = config.as_ref().map_err(Clone::clone)?;
        let valid = provider(&context.config, &credentials)?
            .validate_auth()
            .await
            .is_ok();
        checks.push(serde_json::json!({"name": "planetscale_api", "ok": valid}));
    }
    if online
        && selected_provider == "xata"
        && xata_status.as_ref().is_some_and(|status| status.configured)
    {
        let context = config.as_ref().map_err(Clone::clone)?;
        let valid = provider(&context.config, &credentials)?
            .validate_auth()
            .await
            .is_ok();
        checks.push(serde_json::json!({"name": "xata_api", "ok": valid}));
    }
    let healthy = checks
        .iter()
        .all(|check| check["ok"].as_bool().unwrap_or(false));
    output.data(
        "doctor",
        &serde_json::json!({"healthy": healthy, "checks": checks}),
    )?;
    if healthy {
        Ok(())
    } else {
        Err(RepoboxError::new(
            ErrorKind::Runtime,
            "doctor_checks_failed",
            "one or more Repobox checks failed",
        ))
    }
}

fn completion(output: &Output, shell: CompletionShell) -> Result<()> {
    let (shell, name) = match shell {
        CompletionShell::Bash => (clap_complete::Shell::Bash, "bash"),
        CompletionShell::Elvish => (clap_complete::Shell::Elvish, "elvish"),
        CompletionShell::Fish => (clap_complete::Shell::Fish, "fish"),
        CompletionShell::PowerShell => (clap_complete::Shell::PowerShell, "powershell"),
        CompletionShell::Zsh => (clap_complete::Shell::Zsh, "zsh"),
    };
    let mut source = vec![];
    clap_complete::generate(shell, &mut Cli::command(), "repobox", &mut source);
    if output.json() {
        let source = String::from_utf8(source).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "completion_encode_failed",
                error.to_string(),
            )
        })?;
        output.data(
            "completion",
            &serde_json::json!({"shell": name, "source": source}),
        )
    } else {
        io::stdout().write_all(&source)?;
        Ok(())
    }
}

async fn agent_context(output: &Output, repository: &Path, schemas: bool) -> Result<()> {
    let context = ProjectContext::load(repository).ok();
    let (runtime_driver, detach_supported, recommended_run) =
        agent_runtime_guidance(context.as_ref().map(|context| &context.config));
    let project = if let Some(context) = &context {
        let environment = context.environment(None).await.ok();
        let state = state_store(&context.config, &context.paths)
            .load(context.config.project.id)
            .ok();
        serde_json::json!({
            "repository": context.repository,
            "config_path": context.config_path,
            "config": context.config,
            "current_environment": environment,
            "state": state,
        })
    } else {
        serde_json::Value::Null
    };
    let workspace = match repobox_core::workspace::discover(repository) {
        Some(manifest_path) => {
            let config = WorkspaceConfig::load(&manifest_path)?;
            let code_modes = [
                repobox_core::stack::BindingMode::Shared,
                repobox_core::stack::BindingMode::Local,
                repobox_core::stack::BindingMode::Hosted,
                repobox_core::stack::BindingMode::Image,
                repobox_core::stack::BindingMode::Off,
            ];
            let state_modes = [
                repobox_core::stack::BindingMode::Shared,
                repobox_core::stack::BindingMode::Branch,
                repobox_core::stack::BindingMode::Local,
                repobox_core::stack::BindingMode::Off,
            ];
            let members = config
                .members
                .iter()
                .map(|member| {
                    serde_json::json!({
                        "name": member.name,
                        "repo": crate::git::redact_repository(&member.repo),
                        "path": member.path,
                        "base_branch": member.git.base_branch,
                    })
                })
                .collect::<Vec<_>>();
            let mut bindings = config
                .bindings
                .iter()
                .map(|(name, binding)| {
                    serde_json::json!({
                        "name": name,
                        "member": binding.member,
                        "kind": repobox_core::stack::BindingKind::Code,
                        "default_mode": repobox_core::stack::BindingMode::Shared,
                        "legal_modes": code_modes,
                        "role": binding.role,
                        "namespace_env": null,
                        "publishes": binding.publishes.keys().collect::<Vec<_>>(),
                    })
                })
                .collect::<Vec<_>>();
            bindings.extend(config.state.iter().map(|(name, binding)| {
                let default_mode = match binding.default_mode {
                    repobox_core::workspace::BindingMode::Shared => {
                        repobox_core::stack::BindingMode::Shared
                    }
                    repobox_core::workspace::BindingMode::Local => {
                        repobox_core::stack::BindingMode::Local
                    }
                    repobox_core::workspace::BindingMode::Branch => {
                        repobox_core::stack::BindingMode::Branch
                    }
                    repobox_core::workspace::BindingMode::Hosted => {
                        repobox_core::stack::BindingMode::Hosted
                    }
                    repobox_core::workspace::BindingMode::Off => {
                        repobox_core::stack::BindingMode::Off
                    }
                };
                serde_json::json!({
                    "name": name,
                    "member": null,
                    "kind": repobox_core::stack::BindingKind::State,
                    "default_mode": default_mode,
                    "legal_modes": state_modes,
                    "role": null,
                    "namespace_env": binding.namespace_env,
                    "publishes": [],
                })
            }));
            bindings.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));

            let code_names = config.bindings.keys().cloned().collect::<Vec<_>>();
            let state_names = config.state.keys().cloned().collect::<Vec<_>>();
            let mut all_names = code_names
                .iter()
                .chain(state_names.iter())
                .cloned()
                .collect::<Vec<_>>();
            all_names.sort();
            let environment = match std::env::var("REPOBOX_ENV")
                .ok()
                .filter(|value| !value.is_empty())
            {
                Some(environment) => environment,
                None => crate::git::current_environment(repository)
                    .await
                    .unwrap_or_else(|_| config.data.base_environment.clone()),
            };
            let guards = [
                (
                    repobox_core::stack::GuardCode::SharedTemporalRefused,
                    "a local queue consumer forces temporal to local",
                ),
                (
                    repobox_core::stack::GuardCode::MigrationAgainstSharedDataRefused,
                    "migrations are refused while postgres is shared",
                ),
                (
                    repobox_core::stack::GuardCode::RedisNeverShared,
                    "redis cannot be shared until the shared service requires authentication",
                ),
                (
                    repobox_core::stack::GuardCode::NatsRequiredForOutbox,
                    "a local outbox forces nats to local",
                ),
                (
                    repobox_core::stack::GuardCode::SharedFrontendIsShared,
                    "a shared frontend is never repointed to a local api",
                ),
            ]
            .map(|(code, rule)| serde_json::json!({"code": code.as_str(), "rule": rule}));

            serde_json::json!({
                "manifest_path": manifest_path,
                "id": config.workspace.id,
                "name": config.workspace.name,
                "base_environment": config.data.base_environment,
                "environment": environment,
                "members": members,
                "bindings": bindings,
                "legal_local": all_names,
                "legal_branch": state_names,
                "legal_shared": all_names,
                "legal_hosted": code_names,
                "legal_image": code_names,
                "legal_off": all_names,
                "guards": guards,
                "mode_precedence": [
                    repobox_core::stack::ModeSource::Flag,
                    repobox_core::stack::ModeSource::Env,
                    repobox_core::stack::ModeSource::Guard,
                    repobox_core::stack::ModeSource::Manifest,
                ],
            })
        }
        None => serde_json::Value::Null,
    };
    let mut recommended_sequence = vec![
        "repobox auth status --json --no-input",
        "repobox config detect --json",
        "repobox status --json",
        recommended_run,
    ];
    if !workspace.is_null() {
        recommended_sequence.push("repobox stack up --dry-run --json --no-input");
    }
    let runtime_instances = crate::stack::agent_runtime_instances(repository).await?;
    let data = serde_json::json!({
        "schema_version": 1,
        "tool": {"name": "repobox", "version": env!("CARGO_PKG_VERSION")},
        "contract": {
            "json_flag": "--json",
            "dry_run_flag": "--dry-run",
            "approval_flag": "--yes",
            "non_interactive_flag": "--no-input",
            "stream_format": "jsonl",
            "secrets_in_output": false,
            "authentication": {
                "human_command": "repobox auth login",
                "agent_device_command": "repobox auth login --json --no-input",
                "device_pending_event": "auth_pending",
                "unattended_environment": [
                    "PLANETSCALE_SERVICE_TOKEN_ID",
                    "PLANETSCALE_SERVICE_TOKEN",
                    "REPOBOX_XATA_API_KEY",
                    "XATA_API_KEY"
                ]
            },
            "exit_codes": {
                "1": "runtime",
                "2": "usage",
                "3": "not_found",
                "4": "authentication",
                "5": "conflict",
                "6": "permission"
            }
        },
        "recommended_sequence": recommended_sequence,
        "runtime_guidance": {
            "driver": runtime_driver,
            "detach_supported": detach_supported,
            "run_command": recommended_run,
            "interrupt": "Ctrl-C requests bounded cleanup and waits for managed runtime shutdown",
            "multi_instance": true,
            "instances": runtime_instances
        },
        "database_connection": database_connection_guidance(context.as_ref().map(|context| &context.config)),
        "commands": command_manifest(&Cli::command()),
        "browser_guidance": {
            "runtime": "daytona",
            "skill_command": "repobox browser skill",
            "presets": {"phone": {"css_width":390,"css_height":844,"device_scale_factor":3},"laptop":{"css_width":1440,"css_height":900,"device_scale_factor":2}},
            "session_model": "Persistent browser; calling agent chooses actions. Explicit recording runs.",
            "recording": "Continuous viewport MP4 with cursor; verified downloads; optional captions.",
            "publish": "Explicit PR URL, host gh 2.99+ login, one evidence comment per run.",
            "recovery": "Observe after uncertain actions. Repeat evidence stop for downloads; publish reconciles its exact comment."
        },
        "output_schema_refs": {
            "success": "docs/schemas/success-v1.json",
            "error": "docs/schemas/error-v1.json",
            "stream": "docs/schemas/stream-v1.json",
            "mutation": "docs/schemas/mutation-v1.json",
            "stack_plan": "docs/schemas/stack-plan-v1.json",
            "stack_status": "docs/schemas/stack-status-v1.json",
            "browser_session": "docs/schemas/browser-session-v1.json",
            "evidence_run": "docs/schemas/evidence-run-v1.json"
        },
        "environment_variables": [
            {"name": "REPOBOX_ENV", "secret": false, "purpose": "select the data environment"},
            {"name": "REPOBOX_PLANETSCALE_ORG", "secret": false, "purpose": "default organization during init"},
            {"name": "PLANETSCALE_SERVICE_TOKEN_ID", "secret": false, "purpose": "non-interactive provider authentication"},
            {"name": "PLANETSCALE_SERVICE_TOKEN", "secret": true, "purpose": "non-interactive provider authentication"},
            {"name": "REPOBOX_XATA_API_KEY", "secret": true, "purpose": "preferred non-interactive Xata authentication"},
            {"name": "XATA_API_KEY", "secret": true, "purpose": "fallback non-interactive Xata authentication"},
            {"name": "REPOBOX_BROWSER", "secret": false, "purpose": "browser executable override"},
            {"name": "BROWSER", "secret": false, "purpose": "standard browser executable override"},
            {"name": "NO_COLOR", "secret": false, "purpose": "disable ANSI styling"},
            {"name": "XDG_CONFIG_HOME", "secret": false, "purpose": "user configuration root"},
            {"name": "XDG_STATE_HOME", "secret": false, "purpose": "durable state and jobs root"},
            {"name": "XDG_CACHE_HOME", "secret": false, "purpose": "cache root"},
            {"name": "REPOBOX_LOCAL", "secret": false, "purpose": "comma-separated bindings to run from the working tree"},
            {"name": "REPOBOX_BRANCH", "secret": false, "purpose": "comma-separated stateful services to branch"},
            {"name": "REPOBOX_IMAGE", "secret": false, "purpose": "comma-separated code bindings to run from a digest-pinned preprod image"}
        ],
        "mutations": ["init", "run (first environment)", "pull", "env create", "env delete", "env prune", "service restart", "config update", "stack up", "stack down", "stack prune"],
        "project": project,
        "workspace": workspace,
        "schemas": schemas.then(contract_schemas),
    });
    output.data("agent-context", &data)
}

fn agent_runtime_guidance(config: Option<&RepoboxConfig>) -> (&'static str, bool, &'static str) {
    match config.map(|config| &config.runtime) {
        Some(RuntimeConfig::Compose { .. }) => (
            "compose",
            true,
            "repobox run --detach --yes --json --no-input",
        ),
        Some(RuntimeConfig::Native { .. }) => (
            "native",
            false,
            "repobox run --yes --json --no-input --no-tui",
        ),
        None => (
            "unknown",
            false,
            "repobox run --yes --json --no-input --no-tui",
        ),
    }
}

fn database_connection_guidance(config: Option<&RepoboxConfig>) -> serde_json::Value {
    let provider = config
        .and_then(configured_remote)
        .map_or("planetscale", RemoteServiceConfig::provider_name);
    let mut guidance = serde_json::json!({
        "provider": provider,
        "url_profile": "libpq-16",
        "tls_mode": "verify-full",
        "trust": "system",
        "help_command": "repobox help connections --json",
        "known_adapters": {
            "asyncpg": "pass ssl=True when constructing the connection or pool"
        }
    });
    if provider == "xata" {
        guidance["endpoint"] = serde_json::json!("direct");
        guidance["port"] = serde_json::json!(5432);
        guidance["pooler_allowed"] = serde_json::json!(false);
    }
    guidance
}

fn contract_schemas() -> serde_json::Value {
    serde_json::json!({
        "config": RepoboxConfig::json_schema(),
        "workspace_config": WorkspaceConfig::json_schema(),
        "success": schemars::schema_for!(repobox_core::output::SuccessEnvelope<serde_json::Value>),
        "error": schemars::schema_for!(repobox_core::output::ErrorEnvelope),
        "stream": schemars::schema_for!(repobox_core::output::StreamEvent),
        "mutation": schemars::schema_for!(repobox_core::output::MutationReceipt<serde_json::Value>),
        "dry_run": schemars::schema_for!(repobox_core::output::DryRunPlan),
        "stack_plan": schemars::schema_for!(repobox_core::stack::StackPlan),
        "stack_status": schemars::schema_for!(repobox_core::stack::StackStatus),
        "stack_list": schemars::schema_for!(repobox_core::stack::StackList),
        "browser_session": schemars::schema_for!(crate::browser::BrowserSession),
        "evidence_run": schemars::schema_for!(crate::browser::EvidenceRun),
    })
}

fn command_manifest(command: &clap::Command) -> serde_json::Value {
    let arguments = command
        .get_arguments()
        .map(|argument| {
            serde_json::json!({
                "id": argument.get_id().as_str(),
                "long": argument.get_long(),
                "short": argument.get_short().map(|value| value.to_string()),
                "required": argument.is_required_set(),
                "action": format!("{:?}", argument.get_action()).to_ascii_lowercase(),
                "value_names": argument.get_value_names().map(|values| values.iter().map(ToString::to_string).collect::<Vec<_>>()),
                "environment": argument.get_env().map(|value| value.to_string_lossy()),
                "help": argument.get_help().map(ToString::to_string),
            })
        })
        .collect::<Vec<_>>();
    let subcommands = command
        .get_subcommands()
        .map(command_manifest)
        .collect::<Vec<_>>();
    let mut usage_command = command.clone();
    serde_json::json!({
        "name": command.get_name(),
        "about": command.get_about().map(ToString::to_string),
        "usage": usage_command.render_usage().to_string(),
        "arguments": arguments,
        "subcommands": subcommands,
    })
}

fn help(output: &Output, args: &HelpArgs) -> Result<()> {
    let (topic, body) = match args.topic.as_deref().unwrap_or("overview") {
        "overview" => (
            "overview",
            "Start with `repobox auth login`, then run `repobox run` inside a repository. If no config exists, the setup TUI detects Compose and every Postgres service.",
        ),
        "setup" => (
            "setup",
            "Human: `repobox auth login && repobox run`. Agent: check `repobox auth status --json --no-input`; if approval is needed, run `repobox auth login --json --no-input` and surface its URL/code, then detect and initialize the repository.",
        ),
        "agents" => (
            "agents",
            "Call `repobox agent-context --json` first. Browser auth is agent-operable through `auth login --json --no-input`: surface the `auth_pending` URL/code and wait for `result`. Add `--json` to every command, `--yes --no-input` to approved mutations, and `--dry-run` before destructive or billable operations. Streaming commands emit JSONL.",
        ),
        "data" => (
            "data",
            "Every Git branch, including main, maps deterministically to a separate PlanetScale branch restored from the latest successful base backup. `repobox pull` replaces environment-local data.",
        ),
        "connections" => (
            "connections",
            "PlanetScale URLs use `sslmode=verify-full&sslrootcert=system`; preserve hostname and certificate verification. Local `psql` must be version 16 or newer, otherwise Repobox uses its managed PostgreSQL 18 client. `asyncpg` treats `system` as a filename unless the application passes `ssl=True` when constructing the connection or pool. Never print an injected URL or downgrade TLS to make a driver parse it.",
        ),
        "environments" => (
            "environments",
            "Use `repobox env list`, `env create`, `env delete`, and `env prune --fetch`. Cleanup is explicit; merged branches are only suggested until prune is approved.",
        ),
        "environment" => (
            "environment",
            "Resolution order is flag > environment variable > .repobox.yml > user config > default. Structured input is explicit flag > piped stdin > interactive prompt. Key variables: REPOBOX_ENV, REPOBOX_PLANETSCALE_ORG, PLANETSCALE_SERVICE_TOKEN_ID, PLANETSCALE_SERVICE_TOKEN, REPOBOX_BROWSER, BROWSER, NO_COLOR, and the XDG_*_HOME variables. Secrets are never accepted as flags.",
        ),
        "formatting" => (
            "formatting",
            "Default output is for humans. Add --json for one versioned JSON envelope; streaming commands emit one versioned JSON object per line. Stdout is data, stderr is diagnostics. NO_COLOR disables ANSI and non-TTY streams never receive ANSI.",
        ),
        "config" => (
            "config",
            "`.repobox.yml` (project) and `repobox.workspace.yml` (workspace) are strict and versioned. Scaffold a workspace with `init --workspace`. Use `config schema`, `config schema --workspace`, `config validate` (discovers either file, or pass a path), and RFC 7396 `config update --patch JSON` for the project file. Secrets never belong in either file.",
        ),
        "exit-codes" => (
            "exit-codes",
            "1 runtime, 2 usage, 3 not found, 4 authentication, 5 conflict, 6 permission. A caller-supplied name that resolves to nothing when looked up is not found (3) — a mode flag or command naming no binding, an unknown runtime instance, an undiscoverable manifest — including when the name arrived as a flag value such as `--local NAME`. Names the manifest declares about itself are a different case: an undeclared consumes target or template reference makes the manifest itself invalid, and manifest validation failures are usage (2), as are invocations malformed on their own terms such as an illegal mode for a binding's kind or conflicting mode flags. Exception: `stack exec` after a child that started and completed (including non-zero, including Unix signal death as 128+signal) emits a JSONL result event carrying that child's exit_code and then terminates with the same code; there is no error envelope. A result event means the process exit is the child's code; an error envelope on stderr is a repobox kind (still 1-6). Spawn and setup failures stay native_runtime_failed at exit 1 with no result. JSON errors use `{schema_version,error:{kind,code,message,suggestion}}`.",
        ),
        "stack" => (
            "stack",
            "`repobox.workspace.yml` is discovered upward from `--repo PATH`, must declare version 1, and is strict: remove unknown fields named by a validation error. Run `repobox config schema --workspace --json` for the committed workspace contract. Workspace bindings use shared, local, branch, hosted, image, or off mode: code bindings allow shared/local/hosted/image/off and default to shared, while state bindings allow shared/local/branch/off and declare their manifest fallback with `default_mode`. Resolution precedence is flag > env > guard > manifest; REPOBOX_LOCAL, REPOBOX_BRANCH, and REPOBOX_IMAGE supply env selections. `repobox stack status --json` reports each binding's mode_source, guard.code, and image_digest when image mode is selected. Migrations are refused while postgres is shared. `repobox stack up --dry-run --json` emits the resolved plan and exits without mutation.",
        ),
        unknown => {
            return Err(RepoboxError::new(
                ErrorKind::NotFound,
                "help_topic_not_found",
                format!("unknown help topic `{unknown}`"),
            )
            .with_suggestion(
                "Available topics: setup, agents, data, connections, environment, environments, formatting, config, exit-codes, stack.",
            ));
        }
    };
    output.human_or_data(
        "help",
        &serde_json::json!({"topic": topic, "text": body}),
        body,
    )
}

async fn pull(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    args: &crate::cli::PullArgs,
    cancellation: &OperationCancellation,
) -> Result<()> {
    let context = ProjectContext::load(repository)?;
    let environment = context
        .environment(args.environment.environment.as_deref())
        .await?;
    let options = ProvisionOptions {
        create_backup: args.create_backup,
        wait_for_backup: args.wait,
        selected_services: args.database.iter().cloned().collect(),
    };
    let credentials = credential_store(&context.paths);
    if cli.dry_run {
        let provider = planning_provider(&context.config)?;
        let manager = EnvironmentManager::new(
            &context.config,
            &context.repository,
            &*provider,
            &credentials,
            state_store(&context.config, &context.paths),
            job_store(&context.config, &context.paths),
            output,
        );
        return output.data("pull", &manager.pull_plan(&environment, &options)?);
    }
    confirm(
        cli,
        &format!(
            "Permanently replace data in environment `{environment}` from the latest base backup?"
        ),
    )?;

    let mut restart = false;
    if matches!(context.config.runtime, RuntimeConfig::Compose { .. }) {
        let runtime = compose_runtime(&context, &environment, &BTreeMap::new()).await?;
        restart = runtime.status().await?.running;
        if restart {
            if output.json() {
                runtime.stop_quiet().await?;
            } else {
                runtime.stop().await?;
            }
        }
    }
    let provider = provider(&context.config, &credentials)?;
    let mut manager = EnvironmentManager::new(
        &context.config,
        &context.repository,
        &*provider,
        &credentials,
        state_store(&context.config, &context.paths),
        job_store(&context.config, &context.paths),
        output,
    )
    .with_cancellation(cancellation.clone());
    let mutation = manager.pull(&environment, &options).await?;
    if restart {
        let state = state_store(&context.config, &context.paths).load(context.config.project.id)?;
        let variables = crate::environment::verified_environment_variables(
            &context.config,
            &context.repository,
            &*provider,
            state_for_environment(&state, &environment)?,
            &credentials,
            cancellation,
        )
        .await?;
        let compose = compose_runtime(&context, &environment, &variables).await?;
        if output.json() {
            compose.start_quiet(&variables).await?;
        } else {
            compose.start(&variables, true).await?;
        }
    }
    let reason =
        Some("the previous environment branch is deleted during the forward-only swap".to_owned());
    if output.json() {
        output.stream_mutation(&mutation, None, reason)
    } else {
        output.mutation(
            "pull",
            &mutation,
            &format!("refreshed data for `{environment}`"),
            None,
            reason,
        )
    }
}

async fn compose_runtime(
    context: &ProjectContext,
    environment: &str,
    variables: &BTreeMap<String, String>,
) -> Result<ComposeRuntime> {
    let RuntimeConfig::Compose { compose } = &context.config.runtime else {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "compose_runtime_required",
            "this command requires the Compose runtime",
        ));
    };
    let mut global_environment =
        compose_runtime_variables(available_runtime_variables(context, environment))?;
    global_environment.extend(variables.clone());
    let detection = detect_configuration(
        &context.repository,
        &compose.files,
        &compose.profiles,
        &global_environment,
    )
    .await?;
    let remote_services = context
        .config
        .services
        .values()
        .filter_map(|service| service.local.compose_service.clone())
        .collect::<BTreeSet<_>>();
    let mappings = detection
        .services
        .iter()
        .filter(|service| !remote_services.contains(&service.name))
        .map(|service| {
            (
                service.name.clone(),
                global_environment
                    .keys()
                    .map(|key| (key.clone(), key.clone()))
                    .collect(),
            )
        })
        .collect();
    let branch =
        repobox_core::identity::provider_branch_name(context.config.project.id, environment)?;
    Ok(ComposeRuntime::new(
        &context.repository,
        compose.files.clone(),
        compose.profiles.clone(),
        format!("repobox-{}", branch.trim_start_matches("rbx-")),
        remote_services,
        mappings,
        global_environment,
    ))
}

fn available_runtime_variables(
    context: &ProjectContext,
    environment: &str,
) -> Result<BTreeMap<String, String>> {
    let credentials = credential_store(&context.paths);
    let state = state_store(&context.config, &context.paths).load(context.config.project.id)?;
    let Some(record) = state.environments.get(environment) else {
        return Ok(BTreeMap::new());
    };
    stored_environment_variables(&context.config, record, &credentials)
}

fn compose_runtime_variables(
    variables: Result<BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>> {
    match variables {
        Ok(variables) => Ok(variables),
        // Stop and status must remain usable when a desktop keyring is
        // temporarily unavailable. Log streaming performs a strict lookup
        // first so exact known values can still be added to its redactor.
        Err(error) if error.code == "credential_read_failed" => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

fn runtime_redactor(
    variables: &BTreeMap<String, String>,
) -> repobox_core::redaction::SecretRedactor {
    let mut redactor = repobox_core::redaction::SecretRedactor::default();
    for value in variables.values() {
        redactor.add(value);
    }
    redactor
}

/// Run one stack exec recipe with the resolved process-private environment.
///
/// Stack orchestration remains in `stack.rs`; this function intentionally
/// reuses the native child/process-group/logging path until P3-3 lifts it into
/// `repobox-core`.
pub(crate) struct StackProcessOptions {
    pub(crate) inherit_stdin: bool,
    pub(crate) output_lock: std::sync::Arc<std::sync::Mutex<()>>,
    pub(crate) detach: bool,
    pub(crate) spawned: Option<tokio::sync::oneshot::Sender<SpawnedStackProcess>>,
    pub(crate) supervisor: Option<StackSupervisorLaunch>,
    /// When true, a child that started and completed (including non-zero) is
    /// reported as `Ok(Some(code))` instead of `native_runtime_failed`.
    pub(crate) report_completed_exit: bool,
}

#[derive(Clone)]
pub(crate) struct StackSupervisorLaunch {
    pub(crate) state_path: std::path::PathBuf,
    pub(crate) binding: String,
    pub(crate) launch_token: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StackSupervisorPayload {
    launch_token: String,
    working_directory: std::path::PathBuf,
    argv: Vec<String>,
    variables: BTreeMap<String, String>,
    crash_stage: Option<String>,
}

fn crash_stack_lifecycle_at(stage: &str, configured: Option<&str>) {
    if cfg!(debug_assertions) && configured == Some(stage) {
        std::process::exit(86);
    }
}

#[derive(Debug)]
pub(crate) struct SpawnedStackProcess {
    pub(crate) authorization: Option<tokio::sync::oneshot::Sender<()>>,
}

pub(crate) async fn run_stack_process(
    output: &Output,
    working_directory: &Path,
    argv: &[String],
    variables: &BTreeMap<String, String>,
    redactor: repobox_core::redaction::SecretRedactor,
    cancellation: &OperationCancellation,
    options: StackProcessOptions,
) -> Result<()> {
    run_stack_child(
        output,
        working_directory,
        argv,
        variables,
        redactor,
        cancellation,
        options,
    )
    .await
    .map(|_| ())
}

/// Run one `stack exec` child and, when that child started and completed,
/// return its wait status as an exit code instead of mapping a non-zero
/// status onto `native_runtime_failed`.
///
/// Spawn and setup failures still error with no completed code. Interrupts
/// still return `Ok(None)`, matching [`run_stack_process`]. Unix signal
/// death with no wait-status code uses the conventional 128+signal mapping.
pub(crate) async fn run_stack_exec_process(
    output: &Output,
    working_directory: &Path,
    argv: &[String],
    variables: &BTreeMap<String, String>,
    redactor: repobox_core::redaction::SecretRedactor,
    cancellation: &OperationCancellation,
    options: StackProcessOptions,
) -> Result<Option<u8>> {
    run_stack_child(
        output,
        working_directory,
        argv,
        variables,
        redactor,
        cancellation,
        options,
    )
    .await
}

fn completed_child_exit_code(status: std::process::ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return u8::try_from(code).unwrap_or(1);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128u8.saturating_add(u8::try_from(signal).unwrap_or(u8::MAX));
        }
    }
    1
}

async fn run_stack_child(
    output: &Output,
    working_directory: &Path,
    argv: &[String],
    variables: &BTreeMap<String, String>,
    redactor: repobox_core::redaction::SecretRedactor,
    cancellation: &OperationCancellation,
    options: StackProcessOptions,
) -> Result<Option<u8>> {
    let report_completed_exit = options.report_completed_exit;
    if let Some(supervisor) = options.supervisor {
        spawn_stack_supervisor(
            working_directory,
            argv,
            variables,
            cancellation,
            options.detach,
            options.spawned,
            supervisor,
        )
        .await?;
        return Ok(None);
    }
    let (program, arguments) = argv.split_first().ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "native_command_required",
            "stack exec recipe has an empty command",
        )
        .with_suggestion("Add an exec argv to the local binding in repobox.workspace.yml.")
    })?;
    let mut command = TokioCommand::new(program);
    command
        .args(arguments)
        .current_dir(working_directory)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| stack_process_needs_runtime_environment(name)))
        .envs(variables)
        .stdin(if options.inherit_stdin && !output.json() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .stdout(if options.detach {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(if options.detach {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .kill_on_drop(!options.detach);
    let child_control = RuntimeChildControl::NativeIsolated;
    #[cfg(unix)]
    configure_native_process_group(&mut command, child_control);
    let mut child = command.spawn().map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            format!(
                "could not start stack command `{program}` in {}: {error}",
                working_directory.display()
            ),
        )
        .with_suggestion("Verify the member path and executable, then retry the stack command.")
    })?;
    let pid = child.id().ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "spawned stack process did not expose a process identifier",
        )
        .with_suggestion("Retry `repobox stack up`; no durable stack state was written.")
    })?;
    let process_group_id = i32::try_from(pid).map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "spawned stack process identifier does not fit the platform process-group type",
        )
        .with_suggestion("Retry `repobox stack up`; no durable stack state was written.")
    })?;
    if let Some(spawned) = options.spawned
        && spawned
            .send(SpawnedStackProcess {
                authorization: None,
            })
            .is_err()
    {
        #[cfg(unix)]
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(process_group_id),
            nix::sys::signal::Signal::SIGKILL,
        );
        let _ = child.start_kill();
        return Err(RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "stack supervisor stopped before recording the spawned process",
        )
        .with_suggestion("Retry `repobox stack up`; no durable stack state was written."));
    }
    if options.detach {
        drop(child);
        return Ok(None);
    }
    let stream = RuntimeLogStream::new(
        child,
        child_control,
        false,
        "stack",
        "native_runtime_failed",
        "stack exec process",
    )
    .await?;
    let failure_code = stream.failure_code;
    let process_label = stream.process_label;
    match finish_log_stream(
        output,
        stream,
        LogStreamOptions {
            interruptible: true,
            redactor,
            cancellation: Some(cancellation.clone()),
            output_lock: Some(options.output_lock),
        },
    )
    .await?
    {
        LogStreamFinish::Interrupted => Ok(None),
        LogStreamFinish::Completed(status) if report_completed_exit => {
            Ok(Some(completed_child_exit_code(status)))
        }
        LogStreamFinish::Completed(status) if status.success() => Ok(None),
        LogStreamFinish::Completed(status) => Err(RepoboxError::new(
            ErrorKind::Runtime,
            failure_code,
            format!("{process_label} exited with {status}"),
        )),
    }
}

async fn spawn_stack_supervisor(
    working_directory: &Path,
    argv: &[String],
    variables: &BTreeMap<String, String>,
    cancellation: &OperationCancellation,
    detach: bool,
    spawned: Option<tokio::sync::oneshot::Sender<SpawnedStackProcess>>,
    launch: StackSupervisorLaunch,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let executable = std::env::current_exe().map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            format!("could not locate repobox supervisor executable: {error}"),
        )
    })?;
    let mut command = TokioCommand::new(executable);
    command
        .arg("__repobox-stack-supervisor")
        .arg(&launch.state_path)
        .arg(&launch.binding)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| stack_process_needs_runtime_environment(name)))
        .stdin(Stdio::piped())
        // The private supervisor writes exactly one handoff byte after it has
        // durably registered and observed the pre-exec gate marker.
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(!detach);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            format!("could not start private stack supervisor: {error}"),
        )
    })?;
    let mut handoff = child.stdout.take().ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "private supervisor handoff channel unavailable",
        )
    })?;
    let mut payload = serde_json::to_vec(&StackSupervisorPayload {
        launch_token: launch.launch_token,
        working_directory: working_directory.to_path_buf(),
        argv: argv.to_vec(),
        variables: variables.clone(),
        crash_stage: if cfg!(debug_assertions) {
            std::env::var("REPOBOX_TEST_STACK_CRASH_STAGE").ok()
        } else {
            None
        },
    })
    .map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "could not encode private supervisor payload",
        )
    })?;
    let mut stdin = child.stdin.take().ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "private supervisor stdin unavailable",
        )
    })?;
    payload.push(b'\n');
    stdin.write_all(&payload).await.map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "could not deliver private supervisor payload",
        )
    })?;
    let (authorize, authorization) = tokio::sync::oneshot::channel();
    if let Some(sender) = spawned
        && sender
            .send(SpawnedStackProcess {
                authorization: Some(authorize),
            })
            .is_err()
    {
        let _ = stdin.shutdown().await;
        let _ = child.wait().await;
        return Err(RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "stack coordinator stopped before supervisor authorization",
        ));
    }
    let authorized = tokio::select! {
        result = authorization => result.is_ok(),
        () = cancellation.cancelled() => false,
    };
    if authorized {
        stdin.write_all(b"G").await.map_err(|_| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "native_runtime_failed",
                "could not release private supervisor launch gate",
            )
        })?;
    }
    stdin.shutdown().await.map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "could not finish private supervisor payload",
        )
    })?;
    if !authorized {
        let _ = child.wait().await;
        return Ok(());
    }
    let mut ready = [0_u8; 1];
    let handoff_result =
        tokio::time::timeout(NATIVE_LIFECYCLE_DEADLINE, handoff.read_exact(&mut ready)).await;
    let handoff_error = match handoff_result {
        Err(_) => Some("private supervisor gate handoff deadline expired"),
        Ok(Err(_)) => Some("private supervisor exited before gate handoff"),
        Ok(Ok(_)) if ready != *b"R" => Some("private supervisor returned an invalid gate handoff"),
        Ok(Ok(_)) => None,
    };
    if let Some(message) = handoff_error {
        // A detached child is not kill-on-drop. A failed handoff handshake
        // must therefore stop and reap the private supervisor explicitly.
        let _ = stop_exact_native_child(&mut child).await;
        return Err(RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            message,
        ));
    }
    if detach {
        drop(child);
        return Ok(());
    }
    tokio::select! {
        status = child.wait() => status.map_err(|error| RepoboxError::new(ErrorKind::Runtime, "native_runtime_failed", format!("stack supervisor wait failed: {error}"))).map(|_| ()),
        () = cancellation.cancelled() => { let _ = child.start_kill(); let _ = child.wait().await; Ok(()) }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeWireRequest {
    version: u8,
    identity: repobox_process::NativeControlIdentity,
    request: NativeControlRequest,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeWireReply {
    response: Option<NativeControlResponse>,
    error: Option<NativeWireError>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeWireError {
    code: String,
    message: String,
    suggestion: String,
}

struct NativeSupervisorState {
    child: Option<tokio::process::Child>,
    group_guard: Option<tokio::process::Child>,
    group_guard_identity: Option<String>,
    workload_process_group: Option<i32>,
    pending_restart: Option<PendingNativeRestart>,
    restart_origin_exited: bool,
    payload: StackSupervisorPayload,
    ring: Arc<Mutex<NativeLogRing>>,
    notify: Arc<Notify>,
    state_path: std::path::PathBuf,
    binding: String,
}

struct PendingNativeRestart {
    child: tokio::process::Child,
    group_guard: tokio::process::Child,
    group_guard_identity: String,
    gate: Option<tokio::process::ChildStdin>,
    pid: u32,
    identity: Option<String>,
    gate_released: bool,
    gate_handoff: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
    gate_handed_off: bool,
}

struct ResetNativeFollow(Arc<AtomicBool>);

impl Drop for ResetNativeFollow {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn native_wire_error(message: impl Into<String>) -> NativeWireReply {
    let error = native_control_state_invalid(message);
    NativeWireReply {
        response: None,
        error: Some(NativeWireError {
            code: error.code,
            message: error.message,
            suggestion: error.suggestion.unwrap_or_default(),
        }),
    }
}

fn bounded_native_logs_response(
    mut records: Vec<repobox_process::NativeLogRecord>,
    retention: repobox_process::NativeRetentionCounters,
) -> NativeControlResponse {
    loop {
        let response = NativeControlResponse::Logs {
            records: records.clone(),
            retention: retention.clone(),
        };
        let reply = NativeWireReply {
            response: Some(response.clone()),
            error: None,
        };
        if serde_json::to_vec(&reply)
            .is_ok_and(|frame| frame.len() < repobox_process::NATIVE_CONTROL_MAX_FRAME_BYTES)
        {
            return response;
        }
        if records.is_empty() {
            return NativeControlResponse::Logs { records, retention };
        }
        records.remove(0);
    }
}

async fn write_native_frame(stream: &mut UnixStream, reply: &NativeWireReply) -> Result<()> {
    let mut frame = serde_json::to_vec(reply)
        .map_err(|_| native_control_state_invalid("Native response could not be encoded"))?;
    if frame.len() >= repobox_process::NATIVE_CONTROL_MAX_FRAME_BYTES {
        return Err(native_control_state_invalid(
            "Native response exceeded its bounded frame limit",
        ));
    }
    frame.push(b'\n');
    tokio::time::timeout(
        repobox_process::NATIVE_CONTROL_DEADLINE,
        stream.write_all(&frame),
    )
    .await
    .map_err(|_| native_control_state_invalid("Native response write deadline expired"))?
    .map_err(|_| native_control_state_invalid("Native response write failed"))
}

async fn read_native_frame_with_deadline(
    stream: &mut UnixStream,
    deadline: Duration,
) -> Result<Vec<u8>> {
    let mut frame = Vec::with_capacity(1024);
    let read = tokio::time::timeout(deadline, async {
        loop {
            let byte = stream.read_u8().await?;
            if byte == b'\n' {
                return Ok::<_, std::io::Error>(());
            }
            if frame.len() >= repobox_process::NATIVE_CONTROL_MAX_FRAME_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "frame limit",
                ));
            }
            frame.push(byte);
        }
    })
    .await;
    match read {
        Ok(Ok(())) if !frame.is_empty() => Ok(frame),
        Ok(_) => Err(native_control_state_invalid(
            "Native request was empty or exceeded its bounded frame limit",
        )),
        Err(_) => Err(native_control_state_invalid(
            "Native request read or idle deadline expired",
        )),
    }
}

async fn read_native_frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    read_native_frame_with_deadline(stream, repobox_process::NATIVE_CONTROL_DEADLINE).await
}

async fn drain_native_output<R>(
    mut reader: R,
    stream: NativeLogStream,
    ring: Arc<Mutex<NativeLogRing>>,
    notify: Arc<Notify>,
    redactor: repobox_core::redaction::SecretRedactor,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut assembler = NativeLogAssembler::default();
    let mut chunk = [0_u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let mut retained = ring
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                assembler.ingest(stream, &chunk[..count], &redactor, &mut retained);
                drop(retained);
                notify.notify_waiters();
            }
        }
    }
    let mut retained = ring
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assembler.finish(stream, &redactor, &mut retained);
    drop(retained);
    notify.notify_waiters();
}

const NATIVE_GATE_HANDOFF_MARKER: &[u8] = b"\x1eRBX_HANDOFF\x1f";
const NATIVE_GATE_HANDOFF_DEADLINE: Duration = Duration::from_secs(10);
// Lifecycle mutations may compose the full five-second grace interval, a
// ten-second gate handoff failure, and bounded exact-group reaping. Keep this
// deadline larger than that entire recovery path while leaving generic
// connect/write/idle reads at NATIVE_CONTROL_DEADLINE.
const NATIVE_LIFECYCLE_DEADLINE: Duration = Duration::from_secs(20);
const NATIVE_FULL_GRACE: Duration = Duration::from_secs(5);
const NATIVE_PENDING_REPLACEMENT_GRACE: Duration = Duration::from_millis(100);

async fn drain_gate_handoff_stderr<R>(
    mut reader: R,
    ring: Arc<Mutex<NativeLogRing>>,
    notify: Arc<Notify>,
    redactor: repobox_core::redaction::SecretRedactor,
    handoff: tokio::sync::oneshot::Sender<Result<()>>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut marker = [0_u8; NATIVE_GATE_HANDOFF_MARKER.len()];
    let result = tokio::time::timeout(NATIVE_GATE_HANDOFF_DEADLINE, reader.read_exact(&mut marker))
        .await
        .map_err(|_| native_control_state_invalid("Native gate handoff deadline expired"))
        .and_then(|read| {
            read.map_err(|_| native_control_state_invalid("Native gate handoff marker was absent"))
        })
        .and_then(|_| {
            if marker == NATIVE_GATE_HANDOFF_MARKER {
                Ok(())
            } else {
                Err(native_control_state_invalid(
                    "Native gate handoff was invalid",
                ))
            }
        });
    let handed_off = result.is_ok();
    let _ = handoff.send(result);
    if handed_off {
        drain_native_output(reader, NativeLogStream::Stderr, ring, notify, redactor).await;
    }
}

fn native_redactor(
    variables: &BTreeMap<String, String>,
) -> repobox_core::redaction::SecretRedactor {
    let mut redactor = repobox_core::redaction::SecretRedactor::default();
    for value in variables.values() {
        redactor.add(value);
    }
    redactor
}

fn spawn_native_command(
    payload: &StackSupervisorPayload,
    gated: bool,
) -> Result<(tokio::process::Child, Option<tokio::process::ChildStdin>)> {
    let Some((program, arguments)) = payload.argv.split_first() else {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "native_command_required",
            "stack supervisor received an empty command",
        ));
    };
    let mut command = if gated {
        let mut command = TokioCommand::new("/bin/sh");
        command
            .arg("-c")
            .arg("IFS= read -r gate || exit 125; [ \"$gate\" = G ] || exit 125; printf '\\036RBX_HANDOFF\\037' >&2; exec \"$@\"")
            .arg("repobox-native-gate")
            .arg(program)
            .args(arguments)
            .stdin(Stdio::piped());
        command
    } else {
        let mut command = TokioCommand::new(program);
        command.args(arguments).stdin(Stdio::null());
        command
    };
    command
        .current_dir(&payload.working_directory)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| stack_process_needs_runtime_environment(name)))
        .envs(&payload.variables)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "private supervisor could not start workload",
        )
    })?;
    let gate = child.stdin.take();
    Ok((child, gate))
}

fn spawn_native_group_guard(
    payload: &StackSupervisorPayload,
    process_group: i32,
) -> Result<tokio::process::Child> {
    let mut command = TokioCommand::new("/bin/sh");
    command
        .arg("-c")
        // Keep one exact, verified member alive through the graceful signal,
        // so the PGID cannot be reused before the bounded forced signal.
        .arg("trap '' TERM INT; while IFS= read -r _; do :; done")
        .current_dir(&payload.working_directory)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| stack_process_needs_runtime_environment(name)))
        // The parent-owned pipe is also a death bond: an unjournaled guard
        // exits on EOF if its supervisor dies before durable registration.
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    #[cfg(unix)]
    command.process_group(process_group);
    command.spawn().map_err(|_| {
        native_control_state_invalid("Native workload group guard could not be started")
    })
}

fn validate_native_program(payload: &StackSupervisorPayload) -> Result<()> {
    let Some(program) = payload.argv.first() else {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "native_command_required",
            "stack supervisor received an empty command",
        ));
    };
    let program_path = Path::new(program);
    let candidates = if program_path.components().count() > 1 {
        vec![if program_path.is_absolute() {
            program_path.to_path_buf()
        } else {
            payload.working_directory.join(program_path)
        }]
    } else {
        let path = payload
            .variables
            .get("PATH")
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        std::env::split_paths(&path)
            .map(|directory| directory.join(program_path))
            .collect()
    };
    let executable = candidates.into_iter().any(|candidate| {
        fs::metadata(candidate).is_ok_and(|metadata| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                metadata.is_file()
            }
        })
    });
    if executable {
        Ok(())
    } else {
        Err(RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "private supervisor could not resolve an executable workload program",
        ))
    }
}

fn attach_native_drainers(
    child: &mut tokio::process::Child,
    variables: &BTreeMap<String, String>,
    ring: &Arc<Mutex<NativeLogRing>>,
    notify: &Arc<Notify>,
) -> Result<tokio::sync::oneshot::Receiver<Result<()>>> {
    let stdout = child.stdout.take().ok_or_else(|| {
        native_control_state_invalid("Native workload stdout capture is unavailable")
    })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        native_control_state_invalid("Native workload stderr capture is unavailable")
    })?;
    let redactor = native_redactor(variables);
    tokio::spawn(drain_native_output(
        stdout,
        NativeLogStream::Stdout,
        Arc::clone(ring),
        Arc::clone(notify),
        redactor.clone(),
    ));
    let (handoff, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(drain_gate_handoff_stderr(
        stderr,
        Arc::clone(ring),
        Arc::clone(notify),
        redactor,
        handoff,
    ));
    Ok(receiver)
}

async fn await_native_gate_handoff(
    handoff: &mut Option<tokio::sync::oneshot::Receiver<Result<()>>>,
) -> Result<()> {
    let receiver = handoff
        .take()
        .ok_or_else(|| native_control_state_invalid("Native gate handoff receiver is absent"))?;
    tokio::time::timeout(NATIVE_GATE_HANDOFF_DEADLINE, receiver)
        .await
        .map_err(|_| native_control_state_invalid("Native gate handoff deadline expired"))?
        .map_err(|_| native_control_state_invalid("Native gate handoff channel closed"))?
}

async fn await_pending_native_gate_handoff(pending: &mut PendingNativeRestart) -> Result<()> {
    if pending.gate_handed_off {
        return Ok(());
    }
    await_native_gate_handoff(&mut pending.gate_handoff).await?;
    pending.gate_handed_off = true;
    Ok(())
}

#[cfg(unix)]
fn remove_exact_native_endpoint(endpoint: &Path, device: u64, inode: u64) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let current = fs::symlink_metadata(endpoint).map_err(|_| {
        native_control_state_invalid("Native endpoint disappeared before exact removal")
    })?;
    if current.dev() != device || current.ino() != inode {
        return Err(native_control_state_invalid(
            "Native endpoint identity changed before exact removal",
        ));
    }
    fs::remove_file(endpoint)
        .map_err(|_| native_control_state_invalid("Native endpoint removal failed"))
}

#[cfg(unix)]
const NATIVE_UNIX_SOCKET_PATH_MAX: usize = 104;

#[cfg(unix)]
static NATIVE_UNIX_CWD_LOCK: Mutex<()> = Mutex::new(());

#[cfg(unix)]
struct RestoreNativeCwd(std::path::PathBuf);

#[cfg(unix)]
impl Drop for RestoreNativeCwd {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

#[cfg(unix)]
fn validate_native_endpoint_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.contains('\0') || name == "." || name == ".." {
        return Err(native_control_state_invalid(
            "Native endpoint name is not a state-relative socket",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn unix_sockaddr_path_fits(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    path.as_os_str().as_bytes().len() < NATIVE_UNIX_SOCKET_PATH_MAX
}

#[cfg(unix)]
struct NativeUnixSocketTarget {
    _dir: Option<fs::File>,
    path: std::path::PathBuf,
}

#[cfg(unix)]
fn native_unix_socket_target(parent: &Path, name: &str) -> Result<NativeUnixSocketTarget> {
    validate_native_endpoint_name(name)?;
    let absolute = parent.join(name);
    if unix_sockaddr_path_fits(&absolute) {
        return Ok(NativeUnixSocketTarget {
            _dir: None,
            path: absolute,
        });
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;
        let dir = fs::File::open(parent).map_err(|_| {
            native_control_state_invalid("Native endpoint parent could not be opened")
        })?;
        let path = std::path::PathBuf::from(format!("/proc/self/fd/{}/{}", dir.as_raw_fd(), name));
        if unix_sockaddr_path_fits(&path) {
            return Ok(NativeUnixSocketTarget {
                _dir: Some(dir),
                path,
            });
        }
    }
    Err(native_control_state_invalid(
        "Native endpoint path exceeds the Unix socket address limit",
    ))
}

#[cfg(unix)]
fn connect_native_unix_endpoint_serialized(
    parent: &Path,
    name: &str,
) -> Result<std::os::unix::net::UnixStream> {
    validate_native_endpoint_name(name)?;
    let _guard = NATIVE_UNIX_CWD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let original = std::env::current_dir().map_err(|_| {
        native_control_state_invalid("Native client current directory is unavailable")
    })?;
    let restore = RestoreNativeCwd(original);
    std::env::set_current_dir(parent).map_err(|_| {
        native_control_state_invalid("Native client could not enter its state directory")
    })?;
    let stream = std::os::unix::net::UnixStream::connect(name)
        .map_err(|_| native_control_state_invalid("Native endpoint connection failed"));
    drop(restore);
    stream
}

#[cfg(unix)]
async fn connect_native_unix_endpoint(parent: &Path, name: &str) -> Result<UnixStream> {
    if let Ok(target) = native_unix_socket_target(parent, name) {
        return tokio::time::timeout(
            repobox_process::NATIVE_CONTROL_DEADLINE,
            UnixStream::connect(&target.path),
        )
        .await
        .map_err(|_| native_control_state_invalid("Native endpoint connect deadline expired"))?
        .map_err(|_| native_control_state_invalid("Native endpoint connection failed"));
    }
    let std_stream = connect_native_unix_endpoint_serialized(parent, name)?;
    std_stream
        .set_nonblocking(true)
        .map_err(|_| native_control_state_invalid("Native endpoint connection failed"))?;
    UnixStream::from_std(std_stream)
        .map_err(|_| native_control_state_invalid("Native endpoint connection failed"))
}

#[cfg(unix)]
fn bind_native_unix_listener(parent: &Path, name: &str) -> Result<UnixListener> {
    if let Ok(target) = native_unix_socket_target(parent, name) {
        return UnixListener::bind(&target.path).map_err(|error| {
            native_control_state_invalid(format!(
                "private Native endpoint could not be bound: {error}"
            ))
        });
    }
    validate_native_endpoint_name(name)?;
    let _guard = NATIVE_UNIX_CWD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let original = std::env::current_dir().map_err(|_| {
        native_control_state_invalid("Native supervisor current directory is unavailable")
    })?;
    let restore = RestoreNativeCwd(original);
    std::env::set_current_dir(parent).map_err(|_| {
        native_control_state_invalid("Native supervisor could not enter its state directory")
    })?;
    let listener = UnixListener::bind(name).map_err(|error| {
        native_control_state_invalid(format!(
            "private Native endpoint could not be bound: {error}"
        ))
    });
    drop(restore);
    listener
}

async fn cleanup_provisional_native_group(
    child: &mut Option<tokio::process::Child>,
    group_guard: &mut Option<tokio::process::Child>,
    group_guard_identity: &mut Option<String>,
    process_group: &mut Option<i32>,
) -> Result<()> {
    if let (Some(process_group), Some(guard), Some(identity)) = (
        *process_group,
        group_guard.as_ref(),
        group_guard_identity.as_deref(),
    ) {
        let guard_pid = guard
            .id()
            .ok_or_else(|| native_control_state_invalid("Native group guard pid is absent"))?;
        #[cfg(unix)]
        stop_retained_native_process_group(
            process_group,
            guard_pid,
            identity,
            NativeGroupGrace::PendingReplacement,
        )
        .await?;
    } else {
        // Before the guard identity is available, only the freshly
        // spawned, still-gated child handles authorize cleanup.
        if let Some(owned) = child.as_mut() {
            stop_exact_native_child(owned).await?;
        }
        if let Some(guard) = group_guard.as_mut() {
            reap_native_group_guard(guard).await?;
        }
    }
    *child = None;
    *group_guard = None;
    *group_guard_identity = None;
    *process_group = None;
    Ok(())
}

struct InitialNativeLaunch {
    child: Option<tokio::process::Child>,
    group_guard: Option<tokio::process::Child>,
    group_guard_identity: Option<String>,
    process_group: Option<i32>,
}

impl InitialNativeLaunch {
    async fn cleanup(&mut self) -> Result<()> {
        cleanup_provisional_native_group(
            &mut self.child,
            &mut self.group_guard,
            &mut self.group_guard_identity,
            &mut self.process_group,
        )
        .await
    }
}

struct ProvisionalNativeRestart {
    child: Option<tokio::process::Child>,
    group_guard: Option<tokio::process::Child>,
    group_guard_identity: Option<String>,
    process_group: Option<i32>,
    gate: Option<tokio::process::ChildStdin>,
    pid: Option<u32>,
    identity: Option<String>,
    gate_handoff: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
}

impl ProvisionalNativeRestart {
    fn new() -> Self {
        Self {
            child: None,
            group_guard: None,
            group_guard_identity: None,
            process_group: None,
            gate: None,
            pid: None,
            identity: None,
            gate_handoff: None,
        }
    }

    async fn cleanup(&mut self) -> Result<()> {
        self.gate = None;
        self.gate_handoff = None;
        self.pid = None;
        self.identity = None;
        cleanup_provisional_native_group(
            &mut self.child,
            &mut self.group_guard,
            &mut self.group_guard_identity,
            &mut self.process_group,
        )
        .await
    }

    fn into_pending(mut self) -> Result<PendingNativeRestart> {
        Ok(PendingNativeRestart {
            child: self.child.take().ok_or_else(|| {
                native_control_state_invalid("gated Native replacement child is absent")
            })?,
            group_guard: self.group_guard.take().ok_or_else(|| {
                native_control_state_invalid("Native replacement group guard is absent")
            })?,
            group_guard_identity: self.group_guard_identity.take().ok_or_else(|| {
                native_control_state_invalid("Native replacement group guard identity is absent")
            })?,
            gate: self.gate.take(),
            pid: self.pid.ok_or_else(|| {
                native_control_state_invalid("gated Native replacement pid is absent")
            })?,
            identity: self.identity.take(),
            gate_released: false,
            gate_handoff: self.gate_handoff.take(),
            gate_handed_off: false,
        })
    }
}

async fn fail_provisional_native_restart(
    state: &mut NativeSupervisorState,
    provisional: &mut ProvisionalNativeRestart,
    generation: u64,
    error: RepoboxError,
) -> RepoboxError {
    let _ = provisional.cleanup().await;
    let _ = rollback_native_restart(state, generation);
    error
}

async fn cleanup_failed_initial_native_launch(
    state_path: &Path,
    binding: &str,
    endpoint: &Path,
    endpoint_device: u64,
    endpoint_inode: u64,
    launch: &mut InitialNativeLaunch,
) -> Result<()> {
    let group_error = launch.cleanup().await.err();
    let socket_error = match fs::symlink_metadata(endpoint) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        _ => remove_exact_native_endpoint(endpoint, endpoint_device, endpoint_inode).err(),
    };
    let unregister_error = crate::stack::unregister_stack_supervisor(state_path, binding).err();
    if let Some(error) = group_error.or(socket_error).or(unregister_error) {
        return Err(error);
    }
    Ok(())
}

fn injected_initial_native_setup_error(stage: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "native_runtime_failed",
        format!("injected initial Native setup failure at {stage}"),
    )
}

async fn await_initial_native_setup_test_barrier(
    payload: &StackSupervisorPayload,
    stage: &str,
) -> Result<bool> {
    if !cfg!(debug_assertions) || payload.crash_stage.as_deref() != Some(stage) {
        return Ok(false);
    }
    let ready = payload.working_directory.join(format!(".{stage}.ready"));
    let release = payload.working_directory.join(format!(".{stage}.release"));
    fs::write(&ready, b"ready")
        .map_err(|_| native_control_state_invalid("Native setup test barrier could not start"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !release.exists() {
        if Instant::now() >= deadline {
            return Err(native_control_state_invalid(
                "Native setup test barrier timed out",
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = fs::remove_file(ready);
    let _ = fs::remove_file(release);
    Ok(true)
}

async fn stop_exact_native_child(child: &mut tokio::process::Child) -> Result<()> {
    if child
        .try_wait()
        .map_err(|_| native_control_state_invalid("Native child status failed"))?
        .is_some()
    {
        return Ok(());
    }
    let pid = child
        .id()
        .ok_or_else(|| native_control_state_invalid("Native child pid is absent"))?;
    #[cfg(unix)]
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(
            i32::try_from(pid)
                .map_err(|_| native_control_state_invalid("Native pid exceeds platform range"))?,
        ),
        nix::sys::signal::Signal::SIGTERM,
    );
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        child
            .start_kill()
            .map_err(|_| native_control_state_invalid("Native child kill failed"))?;
        tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .map_err(|_| native_control_state_invalid("Native child remained after forced stop"))?
            .map_err(|_| native_control_state_invalid("Native child reap failed"))?;
    }
    Ok(())
}

async fn reap_native_group_guard(guard: &mut tokio::process::Child) -> Result<()> {
    if tokio::time::timeout(Duration::from_secs(2), guard.wait())
        .await
        .is_err()
    {
        guard
            .start_kill()
            .map_err(|_| native_control_state_invalid("Native group guard kill failed"))?;
        tokio::time::timeout(Duration::from_secs(2), guard.wait())
            .await
            .map_err(|_| native_control_state_invalid("Native group guard remained alive"))?
            .map_err(|_| native_control_state_invalid("Native group guard reap failed"))?;
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum NativeGroupGrace {
    Full,
    PendingReplacement,
}

#[cfg(unix)]
fn native_process_group_alive(process_group: i32) -> Result<bool> {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(-process_group), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => Ok(true),
        Err(nix::errno::Errno::ESRCH) => Ok(false),
        Err(error) => Err(native_control_state_invalid(format!(
            "Native workload group inspection failed: {error}"
        ))),
    }
}

#[cfg(unix)]
async fn stop_retained_native_process_group(
    process_group: i32,
    guard_pid: u32,
    guard_identity: &str,
    grace: NativeGroupGrace,
) -> Result<()> {
    let group = nix::unistd::Pid::from_raw(process_group);
    if !native_process_group_alive(process_group)? {
        return Ok(());
    }
    verify_native_group_guard_identity(guard_pid, guard_identity)?;
    match nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGTERM) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
        Err(error) => {
            return Err(native_control_state_invalid(format!(
                "Native workload group shutdown failed: {error}"
            )));
        }
    }
    let grace = match grace {
        // P1B-9 requires an active/current group to receive the complete
        // graceful interval even if its workload leader exits early. The
        // retained guard keeps the exact PGID authoritative throughout.
        NativeGroupGrace::Full => NATIVE_FULL_GRACE,
        // A gated replacement has not been committed or exposed as current;
        // only its pre-exec cleanup may use the bounded short interval.
        NativeGroupGrace::PendingReplacement => NATIVE_PENDING_REPLACEMENT_GRACE,
    };
    tokio::time::sleep(grace).await;
    if native_process_group_alive(process_group)? {
        verify_native_group_guard_identity(guard_pid, guard_identity)?;
        match nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => {
                return Err(native_control_state_invalid(format!(
                    "Native workload group forced shutdown failed: {error}"
                )));
            }
        }
    }
    for _ in 0..40 {
        loop {
            match nix::sys::wait::waitpid(
                // Reap only children in this exact process group. A global
                // waitpid could steal an old workload exit while a gated
                // replacement is being reconciled.
                nix::unistd::Pid::from_raw(-process_group),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG),
            ) {
                Ok(nix::sys::wait::WaitStatus::StillAlive) | Err(nix::errno::Errno::ECHILD) => {
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if !native_process_group_alive(process_group)? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err(native_control_state_invalid(
        "Native workload group remained after forced shutdown",
    ))
}

fn refresh_native_terminal(state: &mut NativeSupervisorState) -> Result<()> {
    if state.pending_restart.is_some() {
        // An in-flight replacement owns the restart transaction. Leader
        // exit is not a durable terminal state while old-group authority
        // or a gated replacement still exists.
        return Ok(());
    }
    let Some(child) = state.child.as_mut() else {
        return Ok(());
    };
    let Some(status) = child
        .try_wait()
        .map_err(|_| native_control_state_invalid("Native child status failed"))?
    else {
        return Ok(());
    };
    let classification = if status.success() {
        "success"
    } else if status.code().is_some() {
        "failure"
    } else {
        "signal"
    };
    let retention = state
        .ring
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .counters();
    crate::stack::record_native_exit(&state.state_path, &state.binding, classification, retention)?;
    // Do not discard the cached exit status until the terminal journal write
    // is durable. The monitor can retry a transient persistence failure.
    state.child = None;
    Ok(())
}

fn native_restart_fault(stage: &str, configured: Option<&str>) -> bool {
    cfg!(debug_assertions) && configured == Some(stage)
}

fn injected_native_restart_error(stage: &str) -> RepoboxError {
    native_control_state_invalid(format!(
        "injected Native restart transaction abandonment at `{stage}` requires deterministic recovery"
    ))
}

fn native_retention(state: &NativeSupervisorState) -> repobox_process::NativeRetentionCounters {
    state
        .ring
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .counters()
}

fn verify_native_group_guard_identity(pid: u32, expected: &str) -> Result<()> {
    let observed = crate::stack::native_process_start_identity(pid)?;
    if observed == expected {
        Ok(())
    } else {
        Err(native_control_state_invalid(
            "Native group guard identity changed before process-group signal",
        ))
    }
}

fn verify_native_group_guard(state: &NativeSupervisorState) -> Result<(u32, String)> {
    if state.workload_process_group.is_none() {
        return Err(native_control_state_invalid(
            "Native process group is absent before guard verification",
        ));
    }
    let pid = state
        .group_guard
        .as_ref()
        .and_then(tokio::process::Child::id)
        .ok_or_else(|| native_control_state_invalid("Native group guard pid is absent"))?;
    let expected = state
        .group_guard_identity
        .as_deref()
        .ok_or_else(|| native_control_state_invalid("Native group guard identity is absent"))?;
    verify_native_group_guard_identity(pid, expected)?;
    Ok((pid, expected.to_owned()))
}

async fn stop_native_supervisor_group(state: &mut NativeSupervisorState) -> Result<()> {
    if state.workload_process_group.is_none() {
        if state.child.is_none()
            && state.group_guard.is_none()
            && state.group_guard_identity.is_none()
        {
            // A successful Down clears the exact group authority before the
            // supervisor receives its final termination signal. Final
            // teardown must still continue to exact endpoint removal.
            return Ok(());
        }
        return Err(native_control_state_invalid(
            "Native process group authority is partially absent before shutdown",
        ));
    }
    let (guard_pid, guard_identity) = verify_native_group_guard(state)?;
    if let Some(process_group) = state.workload_process_group {
        #[cfg(unix)]
        stop_retained_native_process_group(
            process_group,
            guard_pid,
            &guard_identity,
            NativeGroupGrace::Full,
        )
        .await?;
    }
    state.child = None;
    state.group_guard = None;
    state.group_guard_identity = None;
    state.workload_process_group = None;
    Ok(())
}

async fn stop_pending_native_restart(state: &mut NativeSupervisorState) -> Result<()> {
    if let Some(pending) = state.pending_restart.as_mut() {
        let guard_pid = pending.group_guard.id().ok_or_else(|| {
            native_control_state_invalid("Native replacement guard pid is absent")
        })?;
        verify_native_group_guard_identity(guard_pid, &pending.group_guard_identity)?;
        #[cfg(unix)]
        stop_retained_native_process_group(
            i32::try_from(pending.pid)
                .map_err(|_| native_control_state_invalid("Native pid exceeds platform range"))?,
            guard_pid,
            &pending.group_guard_identity,
            NativeGroupGrace::PendingReplacement,
        )
        .await?;
        // Retain every live handle until exact group cleanup succeeds. A
        // failed re-verification or signal must remain recoverable in memory.
        state.pending_restart = None;
    }
    Ok(())
}

fn rollback_native_restart(state: &mut NativeSupervisorState, generation: u64) -> Result<()> {
    let observed_exit = if let Some(child) = state.child.as_mut() {
        child
            .try_wait()
            .map_err(|_| native_control_state_invalid("Native old child status failed"))?
    } else {
        None
    };
    let classification = observed_exit.as_ref().map_or("failure", |status| {
        if status.success() {
            "success"
        } else if status.code().is_some() {
            "failure"
        } else {
            "signal"
        }
    });
    if observed_exit.is_some() {
        state.child = None;
        state.restart_origin_exited = true;
    }
    crate::stack::abort_native_restart(
        &state.state_path,
        &state.binding,
        generation,
        classification,
        native_retention(state),
    )
}

async fn release_pending_native_gate(state: &mut NativeSupervisorState) -> Result<()> {
    let pending = state
        .pending_restart
        .as_mut()
        .ok_or_else(|| native_control_state_invalid("Native gated replacement is absent"))?;
    if pending.gate_released {
        return Ok(());
    }
    let mut gate = pending
        .gate
        .take()
        .ok_or_else(|| native_control_state_invalid("gated Native replacement stdin is absent"))?;
    gate.write_all(b"G\n")
        .await
        .map_err(|_| native_control_state_invalid("Native restart gate release failed"))?;
    gate.shutdown()
        .await
        .map_err(|_| native_control_state_invalid("Native restart gate close failed"))?;
    pending.gate_released = true;
    Ok(())
}

fn commit_pending_native_restart(state: &mut NativeSupervisorState, generation: u64) -> Result<()> {
    let exited = state
        .pending_restart
        .as_mut()
        .ok_or_else(|| native_control_state_invalid("Native gated replacement is absent"))?
        .child
        .try_wait()
        .map_err(|_| native_control_state_invalid("Native replacement status failed"))?
        .is_some();
    if exited {
        crate::stack::commit_owned_exited_native_restart(
            &state.state_path,
            &state.binding,
            generation,
        )
    } else {
        crate::stack::commit_native_restart(&state.state_path, &state.binding, generation)
    }
}

async fn recover_native_restart(state: &mut NativeSupervisorState) -> Result<()> {
    let journal = crate::stack::native_restart_journal_view(&state.state_path, &state.binding)?;
    match journal.phase {
        "running" | "exited" => {
            if state.pending_restart.is_some() {
                stop_pending_native_restart(state).await?;
            }
            Ok(())
        }
        "restart_intent" => {
            stop_pending_native_restart(state).await?;
            rollback_native_restart(state, journal.generation)
        }
        "restart_gated" => {
            if let Some(process_group) = state.workload_process_group {
                let leader_running = if let Some(old) = state.child.as_mut() {
                    old.try_wait()
                        .map_err(|_| {
                            native_control_state_invalid("Native old child status failed")
                        })?
                        .is_none()
                } else {
                    false
                };
                #[cfg(unix)]
                let group_alive = native_process_group_alive(process_group)?;
                #[cfg(not(unix))]
                let group_alive = leader_running;
                if group_alive && leader_running {
                    stop_pending_native_restart(state).await?;
                    return rollback_native_restart(state, journal.generation);
                }
                if group_alive {
                    // Leader exit is not absence of descendants. Keep the
                    // verified PGID + start identity + group guard until the
                    // old group is proven gone. This is restart-transaction
                    // recovery, not current-group Down, so the pending
                    // replacement interval applies.
                    let (guard_pid, guard_identity) = verify_native_group_guard(state)?;
                    #[cfg(unix)]
                    stop_retained_native_process_group(
                        process_group,
                        guard_pid,
                        &guard_identity,
                        NativeGroupGrace::PendingReplacement,
                    )
                    .await?;
                    state.child = None;
                    state.group_guard = None;
                    state.group_guard_identity = None;
                    state.workload_process_group = None;
                } else {
                    state.child = None;
                    state.group_guard = None;
                    state.group_guard_identity = None;
                    state.workload_process_group = None;
                }
            }
            if let Err(error) = release_pending_native_gate(state).await {
                let _ = stop_pending_native_restart(state).await;
                let _ = crate::stack::abort_native_restart_to_exit(
                    &state.state_path,
                    &state.binding,
                    journal.generation,
                    native_retention(state),
                );
                return Err(error);
            }
            crate::stack::mark_native_restart_gate_released(
                &state.state_path,
                &state.binding,
                journal.generation,
            )?;
            let pending = state
                .pending_restart
                .as_mut()
                .ok_or_else(|| native_control_state_invalid("Native replacement was lost"))?;
            if let Err(error) = await_pending_native_gate_handoff(pending).await {
                let _ = stop_pending_native_restart(state).await;
                let _ = crate::stack::abort_native_restart_to_exit(
                    &state.state_path,
                    &state.binding,
                    journal.generation,
                    native_retention(state),
                );
                return Err(error);
            }
            commit_pending_native_restart(state, journal.generation)?;
            let pending = state
                .pending_restart
                .take()
                .ok_or_else(|| native_control_state_invalid("Native replacement was lost"))?;
            state.workload_process_group =
                Some(i32::try_from(pending.pid).map_err(|_| {
                    native_control_state_invalid("Native pid exceeds platform range")
                })?);
            state.child = Some(pending.child);
            state.group_guard = Some(pending.group_guard);
            state.group_guard_identity = Some(pending.group_guard_identity);
            state.restart_origin_exited = false;
            refresh_native_terminal(state)
        }
        _ => Err(native_control_state_invalid(
            "Native restart phase is invalid",
        )),
    }
}

async fn recover_native_restart_failure(
    state: &mut NativeSupervisorState,
    original: RepoboxError,
) -> RepoboxError {
    match recover_native_restart(state).await {
        Ok(()) => original,
        Err(recovery) => recovery,
    }
}

async fn restart_native_supervisor(
    state: &mut NativeSupervisorState,
) -> Result<NativeControlResponse> {
    recover_native_restart(state).await?;
    refresh_native_terminal(state)?;
    let configured = state.payload.crash_stage.clone();
    if native_restart_fault("before_intent_fsync", configured.as_deref()) {
        return Err(injected_native_restart_error("before_intent_fsync"));
    }
    state.restart_origin_exited = state.child.is_none();
    let generation = crate::stack::begin_native_restart(&state.state_path, &state.binding)?;
    if native_restart_fault(
        "replacement_setup_failure_after_old_exit",
        configured.as_deref(),
    ) {
        let old = state.child.as_mut().ok_or_else(|| {
            native_control_state_invalid("injected Native old workload was already absent")
        })?;
        tokio::time::timeout(Duration::from_secs(2), old.wait())
            .await
            .map_err(|_| native_control_state_invalid("injected Native old exit timed out"))?
            .map_err(|_| native_control_state_invalid("injected Native old exit failed"))?;
        rollback_native_restart(state, generation)?;
        return Err(native_control_state_invalid(
            "injected Native replacement setup failure after old workload exit",
        ));
    }
    if native_restart_fault("after_intent_fsync", configured.as_deref()) {
        return Err(injected_native_restart_error("after_intent_fsync"));
    }
    if native_restart_fault("before_gated_spawn", configured.as_deref()) {
        return Err(injected_native_restart_error("before_gated_spawn"));
    }
    let mut provisional = ProvisionalNativeRestart::new();
    let (replacement, gate) = match spawn_native_command(&state.payload, true) {
        Ok(replacement) => replacement,
        Err(error) => {
            rollback_native_restart(state, generation)?;
            return Err(error);
        }
    };
    provisional.child = Some(replacement);
    provisional.gate = gate;
    let Some(replacement_pid) = provisional
        .child
        .as_ref()
        .and_then(tokio::process::Child::id)
    else {
        return Err(fail_provisional_native_restart(
            state,
            &mut provisional,
            generation,
            native_control_state_invalid("gated Native replacement pid is absent"),
        )
        .await);
    };
    let Ok(replacement_group) = i32::try_from(replacement_pid) else {
        return Err(fail_provisional_native_restart(
            state,
            &mut provisional,
            generation,
            native_control_state_invalid("Native pid exceeds platform range"),
        )
        .await);
    };
    provisional.pid = Some(replacement_pid);
    provisional.process_group = Some(replacement_group);
    if await_initial_native_setup_test_barrier(&state.payload, "restart_group_guard_spawn_failure")
        .await?
    {
        return Err(fail_provisional_native_restart(
            state,
            &mut provisional,
            generation,
            injected_native_restart_error("restart_group_guard_spawn_failure"),
        )
        .await);
    }
    match spawn_native_group_guard(&state.payload, replacement_group) {
        Ok(guard) => provisional.group_guard = Some(guard),
        Err(error) => {
            return Err(fail_provisional_native_restart(
                state,
                &mut provisional,
                generation,
                error,
            )
            .await);
        }
    }
    let Some(replacement_guard_pid) = provisional
        .group_guard
        .as_ref()
        .and_then(tokio::process::Child::id)
    else {
        return Err(fail_provisional_native_restart(
            state,
            &mut provisional,
            generation,
            native_control_state_invalid("Native replacement group guard pid is absent"),
        )
        .await);
    };
    if await_initial_native_setup_test_barrier(
        &state.payload,
        "restart_group_guard_identity_failure",
    )
    .await?
    {
        return Err(fail_provisional_native_restart(
            state,
            &mut provisional,
            generation,
            injected_native_restart_error("restart_group_guard_identity_failure"),
        )
        .await);
    }
    match crate::stack::native_process_start_identity(replacement_guard_pid) {
        Ok(identity) => provisional.group_guard_identity = Some(identity),
        Err(error) => {
            return Err(fail_provisional_native_restart(
                state,
                &mut provisional,
                generation,
                error,
            )
            .await);
        }
    }
    if await_initial_native_setup_test_barrier(&state.payload, "restart_drainer_attach_failure")
        .await?
    {
        return Err(fail_provisional_native_restart(
            state,
            &mut provisional,
            generation,
            injected_native_restart_error("restart_drainer_attach_failure"),
        )
        .await);
    }
    let replacement = provisional
        .child
        .as_mut()
        .ok_or_else(|| native_control_state_invalid("gated Native replacement child is absent"))?;
    match attach_native_drainers(
        replacement,
        &state.payload.variables,
        &state.ring,
        &state.notify,
    ) {
        Ok(handoff) => provisional.gate_handoff = Some(handoff),
        Err(error) => {
            return Err(fail_provisional_native_restart(
                state,
                &mut provisional,
                generation,
                error,
            )
            .await);
        }
    }
    if provisional.child.is_none()
        || provisional.group_guard.is_none()
        || provisional.group_guard_identity.is_none()
        || provisional.pid.is_none()
    {
        return Err(fail_provisional_native_restart(
            state,
            &mut provisional,
            generation,
            native_control_state_invalid("Native replacement ownership is incomplete"),
        )
        .await);
    }
    state.pending_restart = Some(provisional.into_pending()?);
    if native_restart_fault("after_gated_spawn", configured.as_deref())
        || native_restart_fault("before_identity_verification", configured.as_deref())
    {
        let injection_point = if native_restart_fault("after_gated_spawn", configured.as_deref()) {
            "after_gated_spawn"
        } else {
            "before_identity_verification"
        };
        return Err(injected_native_restart_error(injection_point));
    }
    let replacement_identity = match crate::stack::native_process_start_identity(replacement_pid) {
        Ok(identity) => identity,
        Err(error) => return Err(recover_native_restart_failure(state, error).await),
    };
    state
        .pending_restart
        .as_mut()
        .expect("stored Native replacement")
        .identity = Some(replacement_identity.clone());
    if native_restart_fault("after_identity_verification", configured.as_deref())
        || native_restart_fault("before_identity_fsync", configured.as_deref())
    {
        return Err(injected_native_restart_error(
            configured.as_deref().expect("matched crash stage"),
        ));
    }
    let persisted_identity = match crate::stack::record_native_restart_gated(
        &state.state_path,
        &state.binding,
        generation,
        replacement_pid,
        replacement_guard_pid,
    ) {
        Ok(identity) => identity,
        Err(error) => return Err(recover_native_restart_failure(state, error).await),
    };
    if persisted_identity != replacement_identity {
        let error =
            native_control_state_invalid("Native replacement identity changed before persistence");
        return Err(recover_native_restart_failure(state, error).await);
    }
    if ["after_identity_fsync", "before_old_child_stop"]
        .iter()
        .any(|stage| native_restart_fault(stage, configured.as_deref()))
    {
        let injection_point = configured
            .as_deref()
            .expect("matched configured crash stage");
        return Err(injected_native_restart_error(injection_point));
    }
    if native_restart_fault("restart_gated_after_old_leader_exit", configured.as_deref()) {
        if let Some(old) = state.child.as_mut() {
            old.start_kill().map_err(|_| {
                native_control_state_invalid("injected Native old leader kill failed")
            })?;
            tokio::time::timeout(Duration::from_secs(2), old.wait())
                .await
                .map_err(|_| {
                    native_control_state_invalid("injected Native old leader exit timed out")
                })?
                .map_err(|_| {
                    native_control_state_invalid("injected Native old leader reap failed")
                })?;
        }
        return Err(injected_native_restart_error(
            "restart_gated_after_old_leader_exit",
        ));
    }
    if let Err(error) = stop_native_supervisor_group(state).await {
        recover_native_restart(state).await?;
        return Err(error);
    }
    if native_restart_fault("after_old_child_stop", configured.as_deref())
        || native_restart_fault("before_gate_release", configured.as_deref())
    {
        return Err(injected_native_restart_error(
            configured.as_deref().expect("matched crash stage"),
        ));
    }
    if let Err(error) = release_pending_native_gate(state).await {
        recover_native_restart(state).await?;
        return Err(error);
    }
    if let Err(error) = crate::stack::mark_native_restart_gate_released(
        &state.state_path,
        &state.binding,
        generation,
    ) {
        return Err(recover_native_restart_failure(state, error).await);
    }
    if native_restart_fault("after_gate_release", configured.as_deref())
        || native_restart_fault("before_gate_handoff", configured.as_deref())
    {
        return Err(injected_native_restart_error(
            configured.as_deref().expect("matched crash stage"),
        ));
    }
    let pending = state
        .pending_restart
        .as_mut()
        .expect("stored Native replacement");
    if let Err(error) = await_pending_native_gate_handoff(pending).await {
        return Err(recover_native_restart_failure(state, error).await);
    }
    let replacement_exited = if let Ok(status) = state
        .pending_restart
        .as_mut()
        .expect("stored Native replacement")
        .child
        .try_wait()
    {
        status.is_some()
    } else {
        let error = native_control_state_invalid("Native replacement status failed");
        return Err(recover_native_restart_failure(state, error).await);
    };
    if !replacement_exited {
        let observed = match crate::stack::native_process_start_identity(replacement_pid) {
            Ok(identity) => identity,
            Err(error) => return Err(recover_native_restart_failure(state, error).await),
        };
        if observed != replacement_identity {
            recover_native_restart(state).await?;
            return Err(native_control_state_invalid(
                "Native replacement identity changed before gate handoff",
            ));
        }
    }
    if native_restart_fault("after_gate_handoff", configured.as_deref()) {
        return Err(injected_native_restart_error("after_gate_handoff"));
    }
    if let Err(error) = commit_pending_native_restart(state, generation) {
        return Err(recover_native_restart_failure(state, error).await);
    }
    let pending = state
        .pending_restart
        .take()
        .ok_or_else(|| native_control_state_invalid("Native replacement was lost"))?;
    state.workload_process_group = Some(
        i32::try_from(replacement_pid)
            .map_err(|_| native_control_state_invalid("Native pid exceeds platform range"))?,
    );
    state.child = Some(pending.child);
    state.group_guard = Some(pending.group_guard);
    state.group_guard_identity = Some(pending.group_guard_identity);
    state.restart_origin_exited = false;
    refresh_native_terminal(state)?;
    let committed = crate::stack::native_journal_view_owned(&state.state_path, &state.binding)?;
    Ok(NativeControlResponse::Acknowledged {
        phase: committed.phase.to_owned(),
        pid: (committed.phase == "running").then_some(replacement_pid),
        process_start_identity: (committed.phase == "running").then_some(replacement_identity),
    })
}

async fn handle_native_request(
    state: &Arc<tokio::sync::Mutex<NativeSupervisorState>>,
    request: NativeControlRequest,
) -> Result<NativeControlResponse> {
    let mut state = state.lock().await;
    recover_native_restart(&mut state).await?;
    refresh_native_terminal(&mut state)?;
    match request {
        NativeControlRequest::Status => {
            let retention = state
                .ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .counters();
            crate::stack::update_native_retention(&state.state_path, &state.binding, retention)?;
            let view = crate::stack::native_journal_view_owned(&state.state_path, &state.binding)?;
            Ok(NativeControlResponse::Status {
                phase: view.phase.to_owned(),
                pid: (view.phase == "running").then_some(view.identity.pid),
                process_start_identity: (view.phase == "running")
                    .then_some(view.identity.process_start_identity),
                retention: view.retention,
            })
        }
        NativeControlRequest::Tail { count } => {
            if count > repobox_process::NATIVE_LOG_MAX_RECORDS {
                return Err(native_control_state_invalid(
                    "Native tail count exceeds retention limit",
                ));
            }
            let ring = state
                .ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let counters = ring.counters();
            let response = bounded_native_logs_response(ring.tail(count), counters.clone());
            drop(ring);
            crate::stack::update_native_retention(&state.state_path, &state.binding, counters)?;
            Ok(response)
        }
        NativeControlRequest::Restart => restart_native_supervisor(&mut state).await,
        NativeControlRequest::Down | NativeControlRequest::Reconcile => {
            stop_native_supervisor_group(&mut state).await?;
            crate::stack::replace_native_group_guard(
                &state.state_path,
                &state.binding,
                std::process::id(),
            )?;
            let retention = state
                .ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .counters();
            crate::stack::record_native_exit(
                &state.state_path,
                &state.binding,
                "signal",
                retention,
            )?;
            Ok(NativeControlResponse::Acknowledged {
                phase: "exited".to_owned(),
                pid: None,
                process_start_identity: None,
            })
        }
        NativeControlRequest::Follow => unreachable!("follow uses its dedicated stream path"),
    }
}

async fn serve_native_follow(
    mut stream: UnixStream,
    state: Arc<tokio::sync::Mutex<NativeSupervisorState>>,
    follow_active: Arc<AtomicBool>,
) -> Result<()> {
    if follow_active
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return write_native_frame(
            &mut stream,
            &native_wire_error("the exact Native instance already has an active follow subscriber"),
        )
        .await;
    }
    let _reset = ResetNativeFollow(follow_active);
    let (ring, notify) = {
        let state = state.lock().await;
        (Arc::clone(&state.ring), Arc::clone(&state.notify))
    };
    let mut sequence = None;
    loop {
        let records = ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .after(sequence);
        for record in records {
            sequence = Some(record.sequence);
            let retention = ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .counters();
            let reply = NativeWireReply {
                response: Some(bounded_native_logs_response(vec![record], retention)),
                error: None,
            };
            if write_native_frame(&mut stream, &reply).await.is_err() {
                return Ok(());
            }
        }
        if tokio::time::timeout(repobox_process::NATIVE_CONTROL_DEADLINE, notify.notified())
            .await
            .is_err()
        {
            let retention = ring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .counters();
            let keepalive = NativeWireReply {
                response: Some(NativeControlResponse::Logs {
                    records: Vec::new(),
                    retention,
                }),
                error: None,
            };
            if write_native_frame(&mut stream, &keepalive).await.is_err() {
                return Ok(());
            }
        }
    }
}

async fn serve_native_connection(
    mut stream: UnixStream,
    state: Arc<tokio::sync::Mutex<NativeSupervisorState>>,
    follow_active: Arc<AtomicBool>,
    owner_uid: u32,
) -> Result<()> {
    let peer = stream
        .peer_cred()
        .map_err(|_| native_control_state_invalid("Native peer authentication unavailable"))?;
    if peer.uid() != owner_uid {
        return Err(native_control_state_invalid(
            "Native peer uid did not match endpoint owner",
        ));
    }
    let frame = read_native_frame(&mut stream).await?;
    let wire: NativeWireRequest = serde_json::from_slice(&frame)
        .map_err(|_| native_control_state_invalid("Native request frame is invalid"))?;
    if wire.version != repobox_process::NATIVE_CONTROL_PROTOCOL_VERSION {
        return write_native_frame(
            &mut stream,
            &native_wire_error("Native protocol version is unsupported"),
        )
        .await;
    }
    let expected = {
        let state = state.lock().await;
        crate::stack::native_journal_view_owned(&state.state_path, &state.binding)?.identity
    };
    if wire.identity != expected {
        return write_native_frame(
            &mut stream,
            &native_wire_error("Native invocation or instance identity changed"),
        )
        .await;
    }
    if wire.request == NativeControlRequest::Follow {
        return serve_native_follow(stream, state, follow_active).await;
    }
    let reply = match handle_native_request(&state, wire.request).await {
        Ok(response) => NativeWireReply {
            response: Some(response),
            error: None,
        },
        Err(error) => native_wire_error(error.message),
    };
    write_native_frame(&mut stream, &reply).await
}

async fn connect_native_control(
    state_path: &Path,
    binding: &str,
    request: NativeControlRequest,
) -> Result<UnixStream> {
    let view = crate::stack::native_journal_view(state_path, binding)?;
    let parent = state_path
        .parent()
        .ok_or_else(|| native_control_state_invalid("Native state path has no parent"))?;
    let mut stream = connect_native_unix_endpoint(parent, &view.identity.endpoint_name).await?;
    let mut frame = serde_json::to_vec(&NativeWireRequest {
        version: repobox_process::NATIVE_CONTROL_PROTOCOL_VERSION,
        identity: view.identity,
        request,
    })
    .map_err(|_| native_control_state_invalid("Native request could not be encoded"))?;
    if frame.len() >= repobox_process::NATIVE_CONTROL_MAX_FRAME_BYTES {
        return Err(native_control_state_invalid(
            "Native request exceeded its frame limit",
        ));
    }
    frame.push(b'\n');
    tokio::time::timeout(
        repobox_process::NATIVE_CONTROL_DEADLINE,
        stream.write_all(&frame),
    )
    .await
    .map_err(|_| native_control_state_invalid("Native request write deadline expired"))?
    .map_err(|_| native_control_state_invalid("Native request write failed"))?;
    Ok(stream)
}

pub(crate) async fn native_control_request(
    state_path: &Path,
    binding: &str,
    request: NativeControlRequest,
) -> Result<NativeControlResponse> {
    let response_deadline = if matches!(
        &request,
        NativeControlRequest::Restart
            | NativeControlRequest::Down
            | NativeControlRequest::Reconcile
    ) {
        // These operations include P1B-9's unconditional five-second grace
        // interval. Keep their reply deadline bounded but distinct from the
        // five-second request/idle-client deadline.
        NATIVE_LIFECYCLE_DEADLINE
    } else {
        repobox_process::NATIVE_CONTROL_DEADLINE
    };
    let mut stream = connect_native_control(state_path, binding, request).await?;
    let reply: NativeWireReply = serde_json::from_slice(
        &read_native_frame_with_deadline(&mut stream, response_deadline).await?,
    )
    .map_err(|_| native_control_state_invalid("Native response frame is invalid"))?;
    if let Some(error) = reply.error {
        return Err(native_control_state_invalid(error.message));
    }
    let response = reply
        .response
        .ok_or_else(|| native_control_state_invalid("Native response was empty"))?;
    if matches!(response, NativeControlResponse::Acknowledged { .. }) {
        let _ = crate::stack::native_journal_view(state_path, binding)?;
    }
    Ok(response)
}

pub(crate) async fn stream_native_control_logs(
    output: &Output,
    state_path: &Path,
    binding: &str,
) -> Result<()> {
    let mut stream =
        connect_native_control(state_path, binding, NativeControlRequest::Follow).await?;
    loop {
        let reply: NativeWireReply = serde_json::from_slice(&read_native_frame(&mut stream).await?)
            .map_err(|_| native_control_state_invalid("Native follow response is invalid"))?;
        if let Some(error) = reply.error {
            return Err(native_control_state_invalid(error.message));
        }
        if let Some(NativeControlResponse::Logs { records, .. }) = reply.response {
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
}

pub(crate) async fn run_private_stack_supervisor(state_path: &Path, binding: &str) -> Result<()> {
    use std::io::{BufRead as _, Read as _};
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    const MAX_PAYLOAD: u64 = 16 * 1024 * 1024;
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut payload_line = Vec::new();
    std::io::Read::by_ref(&mut input)
        .take(MAX_PAYLOAD)
        .read_until(b'\n', &mut payload_line)
        .map_err(|_| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "native_runtime_failed",
                "invalid private supervisor payload",
            )
        })?;
    let payload: StackSupervisorPayload = serde_json::from_slice(&payload_line).map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            "invalid private supervisor payload",
        )
    })?;
    crate::stack::register_stack_supervisor(state_path, binding, &payload.launch_token)?;
    crash_stack_lifecycle_at("supervisor_registered", payload.crash_stage.as_deref());
    let mut gate = [0_u8; 1];
    if input.read_exact(&mut gate).is_err() || gate != *b"G" {
        crate::stack::unregister_stack_supervisor(state_path, binding)?;
        return Ok(());
    }
    crash_stack_lifecycle_at("supervisor_gate_released", payload.crash_stage.as_deref());
    crate::stack::await_stack_launch_authorization(state_path, binding).await?;
    #[cfg(target_os = "linux")]
    nix::sys::prctl::set_child_subreaper(true).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "native_runtime_failed",
            format!("private supervisor could not become a child reaper: {error}"),
        )
    })?;
    // Install the handler before any workload can exec. If the launching CLI
    // abandons a failed handoff handshake, its SIGTERM is retained until
    // this supervisor reaches the teardown loop instead of bypassing cleanup.
    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|_| native_control_state_invalid("Native supervisor signal handler failed"))?;
    let parent = state_path
        .parent()
        .ok_or_else(|| native_control_state_invalid("Native state path has no private parent"))?;
    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|_| {
        native_control_state_invalid("Native state directory permissions could not be secured")
    })?;
    let endpoint_name = format!("native-{binding}.sock");
    let endpoint = parent.join(&endpoint_name);
    if fs::symlink_metadata(&endpoint).is_ok() {
        return Err(native_control_state_invalid(
            "Native endpoint path already exists; it was retained for inspection",
        ));
    }
    let listener = match bind_native_unix_listener(parent, &endpoint_name) {
        Ok(listener) => listener,
        Err(error) => {
            crate::stack::unregister_stack_supervisor(state_path, binding)?;
            return Err(error);
        }
    };
    // Identity inspect uses the durable absolute path (stat is not subject
    // to sockaddr length). On failure, retain the endpoint for inspection.
    let Ok(metadata) = fs::symlink_metadata(&endpoint) else {
        crate::stack::unregister_stack_supervisor(state_path, binding)?;
        return Err(native_control_state_invalid(
            "Native endpoint identity could not be inspected; it was retained for inspection",
        ));
    };
    let ring = Arc::new(Mutex::new(NativeLogRing::default()));
    let notify = Arc::new(Notify::new());
    let mut launch = InitialNativeLaunch {
        child: None,
        group_guard: None,
        group_guard_identity: None,
        process_group: None,
    };
    let setup = async {
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).map_err(|_| {
            native_control_state_invalid("Native endpoint permissions could not be secured")
        })?;
        let owner_uid = fs::symlink_metadata(parent)
            .map_err(|_| native_control_state_invalid("Native state owner could not be inspected"))?
            .uid();
        if cfg!(debug_assertions)
            && payload.crash_stage.as_deref() == Some("workload_spawn_failure")
        {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "native_runtime_failed",
                "injected private supervisor workload spawn failure",
            ));
        }
        // Resolve the executable before creating the gated child. This
        // preserves the all-bindings launch barrier without letting a
        // successful shell gate hide an absent executable.
        validate_native_program(&payload)?;
        let (child, initial_gate) = spawn_native_command(&payload, true)?;
        launch.child = Some(child);
        let workload_pid = launch
            .child
            .as_ref()
            .expect("stored initial Native child")
            .id()
            .ok_or_else(|| native_control_state_invalid("workload pid unavailable"))?;
        let workload_group = i32::try_from(workload_pid)
            .map_err(|_| native_control_state_invalid("Native pid exceeds platform range"))?;
        launch.process_group = Some(workload_group);
        if await_initial_native_setup_test_barrier(&payload, "initial_group_guard_spawn_failure")
            .await?
        {
            return Err(injected_initial_native_setup_error(
                "initial_group_guard_spawn_failure",
            ));
        }

        launch.group_guard = Some(spawn_native_group_guard(&payload, workload_group)?);
        let group_guard_pid = launch
            .group_guard
            .as_ref()
            .expect("stored initial Native group guard")
            .id()
            .ok_or_else(|| native_control_state_invalid("Native group guard pid unavailable"))?;
        if await_initial_native_setup_test_barrier(&payload, "initial_group_guard_identity_failure")
            .await?
        {
            return Err(injected_initial_native_setup_error(
                "initial_group_guard_identity_failure",
            ));
        }

        let group_guard_identity = crate::stack::native_process_start_identity(group_guard_pid)?;
        launch.group_guard_identity = Some(group_guard_identity);
        if await_initial_native_setup_test_barrier(&payload, "initial_drainer_attach_failure")
            .await?
        {
            return Err(injected_initial_native_setup_error(
                "initial_drainer_attach_failure",
            ));
        }
        let initial_gate_handoff = attach_native_drainers(
            launch.child.as_mut().expect("stored initial Native child"),
            &payload.variables,
            &ring,
            &notify,
        )?;
        if cfg!(debug_assertions)
            && payload.crash_stage.as_deref() == Some("workload_spawn_before_record")
        {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "native_runtime_failed",
                "injected private supervisor crash before workload record",
            ));
        }
        let inject_record_write_failure =
            await_initial_native_setup_test_barrier(&payload, "initial_record_write_failure")
                .await?;
        crate::stack::record_stack_workload(
            state_path,
            binding,
            crate::stack::NativeWorkloadRecord {
                workload_pid,
                endpoint_name: endpoint_name.clone(),
                socket_device: metadata.dev(),
                socket_inode: metadata.ino(),
                group_guard_pid,
                inject_write_failure: inject_record_write_failure,
            },
        )?;
        Ok::<_, RepoboxError>((
            owner_uid,
            workload_pid,
            workload_group,
            group_guard_pid,
            initial_gate,
            initial_gate_handoff,
        ))
    }
    .await;
    let (
        owner_uid,
        _workload_pid,
        workload_group,
        _group_guard_pid,
        mut initial_gate,
        initial_gate_handoff,
    ) = match setup {
        Ok(setup) => setup,
        Err(error) => {
            cleanup_failed_initial_native_launch(
                state_path,
                binding,
                &endpoint,
                metadata.dev(),
                metadata.ino(),
                &mut launch,
            )
            .await?;
            return Err(error);
        }
    };
    let mut supervisor = NativeSupervisorState {
        child: Some(launch.child.take().expect("recorded initial Native child")),
        group_guard: Some(
            launch
                .group_guard
                .take()
                .expect("recorded initial Native group guard"),
        ),
        group_guard_identity: Some(
            launch
                .group_guard_identity
                .take()
                .expect("recorded initial Native group guard identity"),
        ),
        workload_process_group: Some(workload_group),
        pending_restart: None,
        restart_origin_exited: false,
        payload,
        ring,
        notify,
        state_path: state_path.to_path_buf(),
        binding: binding.to_owned(),
    };
    let mut initial_gate_handoff = Some(initial_gate_handoff);
    let launch_handoff = async {
        let initial_gate = initial_gate.as_mut().ok_or_else(|| {
            native_control_state_invalid("initial Native workload gate is unavailable")
        })?;
        initial_gate.write_all(b"G\n").await.map_err(|_| {
            native_control_state_invalid("initial Native workload gate release failed")
        })?;
        initial_gate.shutdown().await.map_err(|_| {
            native_control_state_invalid("initial Native workload gate close failed")
        })?;
        await_native_gate_handoff(&mut initial_gate_handoff).await?;
        let mut handoff = std::io::stdout().lock();
        std::io::Write::write_all(&mut handoff, b"R")
            .map_err(|_| native_control_state_invalid("Native gate handoff failed"))?;
        std::io::Write::flush(&mut handoff)
            .map_err(|_| native_control_state_invalid("Native gate handoff flush failed"))
    }
    .await;
    if let Err(error) = launch_handoff {
        // No post-registration error may bypass exact workload cleanup. Keep
        // the endpoint when cleanup cannot be proven complete.
        stop_native_supervisor_group(&mut supervisor).await?;
        remove_exact_native_endpoint(&endpoint, metadata.dev(), metadata.ino())?;
        return Err(error);
    }
    let supervisor = Arc::new(tokio::sync::Mutex::new(supervisor));
    let follow_active = Arc::new(AtomicBool::new(false));
    let connections = Arc::new(Semaphore::new(
        repobox_process::NATIVE_CONTROL_MAX_CONNECTIONS,
    ));
    let monitor = Arc::clone(&supervisor);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut state = monitor.lock().await;
            let _ = refresh_native_terminal(&mut state);
        }
    });
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let state = Arc::clone(&supervisor);
                let follows = Arc::clone(&follow_active);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = serve_native_connection(stream, state, follows, owner_uid).await;
                });
            }
            _ = terminate.recv() => break,
        }
    }
    let teardown = {
        let mut state = supervisor.lock().await;
        stop_native_supervisor_group(&mut state).await
    };
    teardown?;
    remove_exact_native_endpoint(&endpoint, metadata.dev(), metadata.ino())?;
    Ok(())
}

#[cfg(unix)]
async fn stack_termination_signal() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler can be installed");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

#[cfg(not(unix))]
async fn stack_termination_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn stack_process_needs_runtime_environment(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        matches!(
            name,
            "PATH"
                | "HOME"
                | "USERPROFILE"
                | "XDG_CONFIG_HOME"
                | "XDG_CACHE_HOME"
                | "APPDATA"
                | "LOCALAPPDATA"
                | "TMPDIR"
                | "TEMP"
                | "TMP"
                | "SYSTEMROOT"
                | "PATHEXT"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
                | "VIRTUAL_ENV"
                | "UV_CACHE_DIR"
                | "BUN_INSTALL"
        )
    })
}

fn credential_store(paths: &RepoboxPaths) -> CredentialStore {
    CredentialStore::new(paths.credentials_file())
}

fn configured_remote(config: &RepoboxConfig) -> Option<&RemoteServiceConfig> {
    config
        .services
        .values()
        .next()
        .map(|service| &service.remote)
}

fn provider_remote(config: &RepoboxConfig) -> Result<Option<&RemoteServiceConfig>> {
    let first = configured_remote(config);
    if let Some(first) = first
        && config
            .services
            .values()
            .any(|service| service.remote.provider_name() != first.provider_name())
    {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "mixed_database_providers_unsupported",
            "one Repobox project cannot dispatch database services to multiple providers",
        )
        .with_suggestion(
            "Configure every services.*.remote.provider as planetscale or every one as xata.",
        ));
    }
    if let Some(first @ RemoteServiceConfig::Xata { .. }) = first
        && config.services.values().any(|service| {
            matches!(&service.remote, remote @ RemoteServiceConfig::Xata { .. }
                if xata_defaults_signature(remote) != xata_defaults_signature(first))
        })
    {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "xata_provider_defaults_mismatch",
            "one Repobox project cannot use multiple Xata sizing profiles",
        )
        .with_suggestion(
            "Configure every Xata service with the same region, instance_type, postgres_version, and replicas.",
        ));
    }
    Ok(first)
}

fn xata_defaults_signature(remote: &RemoteServiceConfig) -> (&str, &str, &str, u32) {
    let RemoteServiceConfig::Xata {
        region,
        instance_type,
        postgres_version,
        replicas,
        ..
    } = remote
    else {
        unreachable!("Xata defaults signatures are built only from Xata configuration")
    };
    (region, instance_type, postgres_version, *replicas)
}

fn xata_defaults(remote: &RemoteServiceConfig) -> Result<XataDefaults> {
    let RemoteServiceConfig::Xata {
        region,
        instance_type,
        postgres_version,
        replicas,
        ..
    } = remote
    else {
        unreachable!("xata defaults are built only from Xata configuration")
    };
    let replicas = u8::try_from(*replicas).map_err(|_| {
        RepoboxError::new(
            ErrorKind::Usage,
            "xata_replica_count_invalid",
            format!("Xata replica count {replicas} exceeds the supported range"),
        )
        .with_suggestion("Set services.*.remote.replicas to a value between 0 and 255.")
    })?;
    Ok(XataDefaults::new(
        region,
        instance_type,
        postgres_version,
        replicas,
    ))
}

fn construct_xata_client(
    remote: &RemoteServiceConfig,
    credentials: XataCredentials,
) -> Result<Box<dyn DatabaseProvider>> {
    let RemoteServiceConfig::Xata { .. } = remote else {
        return Err(StackErrorCode::WorkspaceBranchXataInvalid
            .error("workspace branch provider must be Xata"));
    };
    Ok(Box::new(XataClient::new(
        credentials,
        xata_defaults(remote)?,
    )?))
}

struct FreshWorkspaceXataCredential<'a> {
    api_key: &'a str,
    materialized_at: Instant,
}

fn workspace_xata_client(
    descriptor: &StateBranchConfig,
    configured: &RemoteServiceConfig,
    credential: FreshWorkspaceXataCredential<'_>,
    now: Instant,
) -> Result<Box<dyn DatabaseProvider>> {
    descriptor.validate_xata()?;
    let expected = descriptor.xata_remote()?;
    if &expected != configured
        || credential.api_key.is_empty()
        || credential.api_key.trim() != credential.api_key
        || now.saturating_duration_since(credential.materialized_at) > Duration::from_secs(30)
    {
        return Err(StackErrorCode::WorkspaceBranchXataInvalid.error(
            "workspace Xata descriptor and freshly materialized credential did not pass the construction boundary",
        ));
    }
    construct_xata_client(configured, XataCredentials::new(credential.api_key))
}

fn provider(config: &RepoboxConfig, store: &CredentialStore) -> Result<Box<dyn DatabaseProvider>> {
    match provider_remote(config)? {
        Some(remote @ RemoteServiceConfig::Xata { .. }) => {
            let (credentials, _) = store.xata_credentials()?;
            construct_xata_client(remote, credentials)
        }
        Some(RemoteServiceConfig::Planetscale { .. }) | None => {
            let (credentials, _) = store.provider_credentials()?;
            Ok(Box::new(PlanetScaleClient::new(credentials)?))
        }
    }
}

fn planning_provider(config: &RepoboxConfig) -> Result<Box<dyn DatabaseProvider>> {
    match provider_remote(config)? {
        Some(remote @ RemoteServiceConfig::Xata { .. }) => {
            construct_xata_client(remote, XataCredentials::new("planning-only"))
        }
        Some(RemoteServiceConfig::Planetscale { .. }) | None => Ok(Box::new(
            PlanetScaleClient::new(PlanetScaleCredentials::service_token("", ""))?,
        )),
    }
}

fn confirm(cli: &Cli, message: &str) -> Result<()> {
    confirm_with(cli, message, io::stdin().is_terminal(), || {
        let mut response = String::new();
        io::stdin().read_line(&mut response)?;
        Ok(response)
    })
}

fn confirm_with(
    cli: &Cli,
    message: &str,
    interactive: bool,
    mut read_response: impl FnMut() -> Result<String>,
) -> Result<()> {
    if cli.dry_run || cli.yes {
        return Ok(());
    }
    if cli.no_input || !interactive {
        return Err(
            RepoboxError::new(ErrorKind::Usage, "confirmation_required", message)
                .with_suggestion("Review with `--dry-run --json`, then rerun with `--yes`."),
        );
    }
    eprint!("{message} [y/N] ");
    io::stderr().flush()?;
    let response = read_response()?;
    if matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(RepoboxError::new(
            ErrorKind::Usage,
            "operation_canceled",
            "operation was not approved",
        ))
    }
}

fn reject_symbolic_job_mutation(id: &str) -> Result<()> {
    if id == "latest" {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "exact_job_id_required",
            "mutating job commands require an exact UUID; `latest` is read-only",
        )
        .with_suggestion("Run `repobox job view latest --json`, then pass its exact job ID."));
    }
    Ok(())
}

fn resolve_job(
    store: &repobox_core::jobs::JobStore,
    id: &str,
) -> Result<repobox_core::jobs::JobRecord> {
    if id == "latest" {
        store.latest()
    } else {
        let id = Uuid::parse_str(id).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Usage,
                "invalid_job_id",
                format!("`{id}` is not a job UUID: {error}"),
            )
        })?;
        store.get(id)
    }
}

fn parse_compose_log(line: &str) -> (String, String) {
    line.split_once(" | ").map_or_else(
        || ("service".to_owned(), line.to_owned()),
        |(service, line)| (service.trim().to_owned(), line.to_owned()),
    )
}

fn authentication_input_required() -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Authentication,
        "authentication_input_required",
        "token ID and token are required in non-interactive mode",
    )
    .with_suggestion(
        "Set PLANETSCALE_SERVICE_TOKEN_ID and PLANETSCALE_SERVICE_TOKEN, then rerun the command.",
    )
}

fn open_browser(url: &str) -> bool {
    if let Some(browser) =
        std::env::var_os("REPOBOX_BROWSER").or_else(|| std::env::var_os("BROWSER"))
    {
        return std::process::Command::new(browser)
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok();
    }
    #[cfg(target_os = "macos")]
    let command = ("open", vec![url]);
    #[cfg(not(target_os = "macos"))]
    let command = ("xdg-open", vec![url]);
    std::process::Command::new(command.0)
        .args(command.1)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

fn read_telemetry(path: &Path) -> Result<bool> {
    match fs::read_to_string(path) {
        Ok(contents) => {
            let value: serde_yaml_ng::Value =
                serde_yaml_ng::from_str(&contents).map_err(|error| {
                    RepoboxError::new(ErrorKind::Runtime, "user_config_invalid", error.to_string())
                })?;
            Ok(value
                .get("telemetry")
                .and_then(|value| value.get("enabled"))
                .and_then(serde_yaml_ng::Value::as_bool)
                .unwrap_or(false))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use repobox_core::config::{NativeConfig, RemoteServiceConfig, RepoboxConfig, RuntimeConfig};
    use repobox_core::identity::{namespace_prefix, provider_branch_name};
    use repobox_core::paths::RepoboxPaths;
    use repobox_core::provider::{
        Branch, CreateBranchRequest, Database, DatabaseProvider, ObservedBranch,
        ObservedBranchListing, ProviderCapabilities,
    };
    use repobox_core::workspace::StateBranchConfig;
    use repobox_core::{ErrorKind, RepoboxError};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

    use super::{
        AuthPending, FreshWorkspaceXataCredential, OperationCancellation, RemoteStackFactory,
        agent_runtime_guidance, compose_runtime_variables, confirm_with,
        database_connection_guidance, finish_compose_shutdown, planning_provider,
        stack_command_with_factory, stack_process_needs_runtime_environment, workspace_xata_client,
    };

    #[test]
    fn workspace_xata_factory_adapter_rejects_empty_planetscale_mismatch_and_stale_credential_before_construction()
     {
        let descriptor = StateBranchConfig {
            provider: "xata".to_owned(),
            organization: "org".to_owned(),
            project: "project".to_owned(),
            base_branch: "preprod".to_owned(),
            region: "us-west-2".to_owned(),
            instance_type: "xata.small".to_owned(),
            postgres_version: "18".to_owned(),
            replicas: 1,
            runtime_role: "pepper_app".to_owned(),
        };
        let remote = descriptor.xata_remote().unwrap();
        let now = Instant::now();
        assert_eq!(
            workspace_xata_client(
                &descriptor,
                &remote,
                FreshWorkspaceXataCredential {
                    api_key: "",
                    materialized_at: now
                },
                now
            )
            .err()
            .unwrap()
            .code,
            "workspace_branch_xata_invalid"
        );
        let planetscale = RemoteServiceConfig::planetscale("org", "db", "main", "PS-10");
        assert!(
            workspace_xata_client(
                &descriptor,
                &planetscale,
                FreshWorkspaceXataCredential {
                    api_key: "key",
                    materialized_at: now
                },
                now
            )
            .is_err()
        );
        let mut mismatch = descriptor.clone();
        mismatch.project = "other".to_owned();
        assert!(
            workspace_xata_client(
                &mismatch,
                &remote,
                FreshWorkspaceXataCredential {
                    api_key: "key",
                    materialized_at: now
                },
                now
            )
            .is_err()
        );
        assert!(
            workspace_xata_client(
                &descriptor,
                &remote,
                FreshWorkspaceXataCredential {
                    api_key: "key",
                    materialized_at: now.checked_sub(Duration::from_secs(31)).unwrap()
                },
                now
            )
            .is_err()
        );
        assert_eq!(
            workspace_xata_client(
                &descriptor,
                &remote,
                FreshWorkspaceXataCredential {
                    api_key: "key",
                    materialized_at: now
                },
                now
            )
            .unwrap()
            .name(),
            "xata"
        );
    }
    use crate::cli::{
        Cli, ColorChoice, EnvironmentSelector, StackCommand, StackListArgs, StackPruneArgs,
    };
    use crate::output::Output;
    use crate::stamp::{StampIdentity, StampRequest, StampRunner};
    use url::Url;

    #[derive(Clone)]
    struct AppFakeProvider {
        branch: ObservedBranch,
        present: Arc<AtomicBool>,
        network_reads: Arc<AtomicUsize>,
        deletes: Arc<AtomicUsize>,
        /// Every `organization/database` pair the registry walked, in order.
        listed_targets: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl DatabaseProvider for AppFakeProvider {
        fn name(&self) -> &'static str {
            "fake-xata"
        }

        async fn validate_auth(&self) -> repobox_core::Result<ProviderCapabilities> {
            Ok(ProviderCapabilities::default())
        }

        async fn list_databases(&self, _organization: &str) -> repobox_core::Result<Vec<Database>> {
            unreachable!("not used by stack routing proof")
        }

        async fn list_branches(
            &self,
            _organization: &str,
            _database: &str,
        ) -> repobox_core::Result<Vec<Branch>> {
            unreachable!("observed listing is required")
        }

        async fn get_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
        ) -> repobox_core::Result<Branch> {
            unreachable!("observed lookup is required")
        }

        async fn create_branch(
            &self,
            _request: &CreateBranchRequest,
        ) -> repobox_core::Result<Branch> {
            unreachable!("not used by stack routing proof")
        }

        async fn rename_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
            _new_name: &str,
        ) -> repobox_core::Result<Branch> {
            unreachable!("not used by stack routing proof")
        }

        async fn delete_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
        ) -> repobox_core::Result<()> {
            unreachable!("immutable delete is required")
        }

        async fn list_observed_branches(
            &self,
            organization: &str,
            database: &str,
        ) -> repobox_core::Result<ObservedBranchListing> {
            self.network_reads.fetch_add(1, Ordering::SeqCst);
            self.listed_targets
                .lock()
                .unwrap()
                .push(format!("{organization}/{database}"));
            Ok(ObservedBranchListing {
                branches: vec![self.branch.branch.clone()],
                observed_at: self.branch.observed_at,
            })
        }

        async fn get_observed_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch_id: &str,
        ) -> repobox_core::Result<ObservedBranch> {
            self.network_reads.fetch_add(1, Ordering::SeqCst);
            if self.present.load(Ordering::SeqCst) {
                Ok(self.branch.clone())
            } else {
                Err(RepoboxError::new(
                    ErrorKind::NotFound,
                    "branch_not_found",
                    "fake branch absent",
                ))
            }
        }

        async fn delete_branch_by_id(
            &self,
            _organization: &str,
            _database: &str,
            _branch_id: &str,
        ) -> repobox_core::Result<()> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            self.present.store(false, Ordering::SeqCst);
            Ok(())
        }

        async fn direct_connection_url(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
        ) -> repobox_core::Result<Url> {
            self.network_reads.fetch_add(1, Ordering::SeqCst);
            Ok(Url::parse("postgresql://localhost/fake").unwrap())
        }
    }

    struct AppFakeStamp {
        identity: StampIdentity,
        reads: Arc<AtomicUsize>,
    }

    impl StampRunner for AppFakeStamp {
        fn write<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _request: &'a StampRequest,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = repobox_core::Result<()>> + Send + 'a>> {
            Box::pin(async { unreachable!("not used by stack routing proof") })
        }

        fn verify<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _request: &'a StampRequest,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = repobox_core::Result<()>> + Send + 'a>> {
            Box::pin(async { unreachable!("not used by stack routing proof") })
        }

        fn runtime_role<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _request: &'a StampRequest,
            _role: &'a str,
            _password: &'a str,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = repobox_core::Result<Url>> + Send + 'a>> {
            Box::pin(async { unreachable!("not used by stack routing proof") })
        }

        fn inspect<'a>(
            &'a self,
            _repository: &'a Path,
            _direct_url: &'a Url,
            _cancellation: &'a OperationCancellation,
        ) -> Pin<Box<dyn Future<Output = repobox_core::Result<StampIdentity>> + Send + 'a>>
        {
            Box::pin(async move {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(self.identity.clone())
            })
        }
    }

    struct CountingRemoteFactory {
        credential_loads: Arc<AtomicUsize>,
        provider_calls: Arc<AtomicUsize>,
        network_reads: Arc<AtomicUsize>,
        deletes: Arc<AtomicUsize>,
        stamp_reads: Arc<AtomicUsize>,
        provider: AppFakeProvider,
        stamp: AppFakeStamp,
        interactive: bool,
        response: &'static str,
        paths: RepoboxPaths,
        listed_targets: Arc<Mutex<Vec<String>>>,
        /// The Modal credential posture, pinned rather than sniffed.
        modal: bool,
        /// The refusal `provider()` answers with, standing in for a Xata
        /// credential lookup that found nothing. `None` is a key that loads.
        xata_refusal: Option<&'static str>,
    }

    /// The stamped sandbox the fake provider serves, so a test can pin the
    /// identity anchor and the Xata coordinates it expects the registry to
    /// resolve.
    struct RemoteSandboxFixture {
        project_id: Uuid,
        organization: &'static str,
        database: &'static str,
    }

    impl CountingRemoteFactory {
        fn new(interactive: bool, response: &'static str) -> Self {
            Self::with_sandbox(
                interactive,
                response,
                RemoteSandboxFixture {
                    project_id: Uuid::parse_str("018f2c9a-1234-7123-8123-123456789abc").unwrap(),
                    organization: "acme",
                    database: "prj_demo",
                },
            )
        }

        fn with_sandbox(
            interactive: bool,
            response: &'static str,
            sandbox: RemoteSandboxFixture,
        ) -> Self {
            let RemoteSandboxFixture {
                project_id,
                organization,
                database,
            } = sandbox;
            let environment = "feature-app-routing";
            let name = provider_branch_name(project_id, environment).unwrap();
            let created_at = chrono::Utc::now() - chrono::Duration::hours(100);
            let branch = ObservedBranch {
                branch: Branch {
                    id: "branch-id-app-routing".to_owned(),
                    name: name.clone(),
                    state: "ready".to_owned(),
                    ready: true,
                    production: false,
                    created_at,
                },
                observed_at: created_at + chrono::Duration::hours(100),
            };
            let network_reads = Arc::new(AtomicUsize::new(0));
            let deletes = Arc::new(AtomicUsize::new(0));
            let stamp_reads = Arc::new(AtomicUsize::new(0));
            let listed_targets = Arc::new(Mutex::new(Vec::new()));
            let root = tempfile::tempdir().unwrap().keep();
            Self {
                credential_loads: Arc::new(AtomicUsize::new(0)),
                provider_calls: Arc::new(AtomicUsize::new(0)),
                network_reads: Arc::clone(&network_reads),
                deletes: Arc::clone(&deletes),
                stamp_reads: Arc::clone(&stamp_reads),
                listed_targets: Arc::clone(&listed_targets),
                provider: AppFakeProvider {
                    branch,
                    present: Arc::new(AtomicBool::new(true)),
                    network_reads,
                    deletes,
                    listed_targets,
                },
                stamp: AppFakeStamp {
                    identity: StampIdentity {
                        project_id,
                        environment: environment.to_owned(),
                        provider: "xata".to_owned(),
                        organization: organization.to_owned(),
                        database_name: database.to_owned(),
                        branch: name,
                        namespace: namespace_prefix(project_id, environment).unwrap(),
                        source_branch: environment.to_owned(),
                    },
                    reads: stamp_reads,
                },
                interactive,
                response,
                paths: RepoboxPaths {
                    config_dir: root.join("config"),
                    state_dir: root.join("state"),
                    cache_dir: root.join("cache"),
                },
                modal: true,
                xata_refusal: None,
            }
        }

        /// The posture issue #252 reports: Modal by name, no Xata key.
        fn without_a_xata_key(mut self) -> Self {
            self.xata_refusal = Some(crate::remote_credentials::XATA_API_KEY_MISSING);
            self
        }

        /// A Xata credential that is present and will not load — a failure, not
        /// a posture, and never covered by a per-provider skip.
        fn with_an_unloadable_xata_key(mut self) -> Self {
            self.xata_refusal = Some("database_credential_invalid");
            self
        }

        fn without_modal_credentials(mut self) -> Self {
            self.modal = false;
            self
        }
    }

    impl RemoteStackFactory for CountingRemoteFactory {
        fn confirm_prune(&self, cli: &Cli) -> repobox_core::Result<()> {
            confirm_with(cli, "confirm?", self.interactive, || {
                Ok(self.response.to_owned())
            })
        }

        fn provider(
            &self,
            _context: &super::RemoteRegistryContext,
        ) -> repobox_core::Result<Box<dyn DatabaseProvider>> {
            self.credential_loads.fetch_add(1, Ordering::SeqCst);
            self.provider_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(code) = self.xata_refusal {
                return Err(RepoboxError::new(
                    ErrorKind::Authentication,
                    code,
                    "Xata credentials are not configured",
                ));
            }
            Ok(Box::new(self.provider.clone()))
        }

        fn stamp_runner(&self) -> &dyn crate::stamp::StampRunner {
            &self.stamp
        }

        fn paths(&self, _context: &super::RemoteRegistryContext) -> RepoboxPaths {
            self.paths.clone()
        }

        /// Pinned, never read from the environment: whether the developer
        /// running these tests happens to have a Modal token exported or a
        /// `~/.modal.toml` on disk must not decide which branch a remote
        /// surface takes.
        fn modal_credentials_present(&self) -> bool {
            self.modal
        }
    }

    #[test]
    fn stack_process_environment_allowlist_excludes_parent_credentials() {
        assert!(stack_process_needs_runtime_environment(
            std::ffi::OsStr::new("PATH")
        ));
        assert!(stack_process_needs_runtime_environment(
            std::ffi::OsStr::new("VIRTUAL_ENV")
        ));
        assert!(!stack_process_needs_runtime_environment(
            std::ffi::OsStr::new("AWS_SECRET_ACCESS_KEY")
        ));
        assert!(!stack_process_needs_runtime_environment(
            std::ffi::OsStr::new("INFISICAL_TOKEN")
        ));
    }

    #[test]
    fn auth_pending_contains_only_public_handoff_values() {
        let value = serde_json::to_value(AuthPending {
            status: "pending",
            method: "browser_oauth",
            verification_url: "https://example.test/device",
            user_code: "ABCD-EFGH",
            browser_opened: false,
            expires_in_seconds: 300,
        })
        .unwrap();
        let mut keys = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "browser_opened",
                "expires_in_seconds",
                "method",
                "status",
                "user_code",
                "verification_url",
            ]
        );
    }

    #[test]
    fn compose_recovery_only_suppresses_keyring_read_failures() {
        let keyring_error = RepoboxError::new(
            ErrorKind::Runtime,
            "credential_read_failed",
            "keyring unavailable",
        );
        assert_eq!(
            compose_runtime_variables(Err(keyring_error)).unwrap(),
            BTreeMap::new()
        );

        let decode_error = RepoboxError::new(
            ErrorKind::Runtime,
            "credential_decode_failed",
            "malformed credential",
        );
        assert_eq!(
            compose_runtime_variables(Err(decode_error))
                .unwrap_err()
                .code,
            "credential_decode_failed"
        );
    }

    #[test]
    fn agent_runtime_guidance_uses_detach_only_for_compose() {
        let compose = RepoboxConfig::new_compose("compose", vec![PathBuf::from("compose.yml")]);
        let (_, detach_supported, command) = agent_runtime_guidance(Some(&compose));
        assert!(detach_supported);
        assert!(command.contains("--detach"));

        let mut native = compose;
        native.runtime = RuntimeConfig::Native {
            native: NativeConfig {
                command: vec!["cargo".to_owned(), "run".to_owned()],
                interactive: true,
                working_directory: PathBuf::from("."),
            },
        };
        let (driver, detach_supported, command) = agent_runtime_guidance(Some(&native));
        assert_eq!(driver, "native");
        assert!(!detach_supported);
        assert!(command.contains("--no-tui"));
        assert!(!command.contains("--detach"));
    }

    #[test]
    fn database_connection_guidance_is_secure_and_actionable() {
        let guidance = database_connection_guidance(None);
        assert_eq!(guidance["provider"], "planetscale");
        assert_eq!(guidance["url_profile"], "libpq-16");
        assert_eq!(guidance["tls_mode"], "verify-full");
        assert_eq!(guidance["trust"], "system");
        assert_eq!(
            guidance["known_adapters"]["asyncpg"],
            "pass ssl=True when constructing the connection or pool"
        );
        assert_eq!(guidance["help_command"], "repobox help connections --json");
        assert!(!guidance.to_string().contains("password"));
    }

    #[test]
    fn xata_configuration_selects_xata_provider_and_direct_connection_guidance() {
        let config = RepoboxConfig::from_yaml(
            r#"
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
"#,
        )
        .unwrap();

        assert_eq!(planning_provider(&config).unwrap().name(), "xata");
        let guidance = database_connection_guidance(Some(&config));
        assert_eq!(guidance["provider"], "xata");
        assert_eq!(guidance["endpoint"], "direct");
        assert_eq!(guidance["port"], 5432);
        assert_eq!(guidance["pooler_allowed"], false);
        assert_eq!(guidance["tls_mode"], "verify-full");
    }

    #[tokio::test]
    async fn stack_remote_dependencies_are_xata_only_and_local_paths_are_provider_free() {
        let mut config = RepoboxConfig::from_yaml(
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
    remote: { provider: xata, organization: acme, project: prj_demo, base_branch: release }
    env: { pooled: DATABASE_URL, direct: DIRECT_DATABASE_URL }
  replica:
    kind: postgres
    primary: false
    local: {}
    remote: { provider: xata, organization: acme, project: prj_demo, base_branch: preprod }
    env: { pooled: REPLICA_URL, direct: REPLICA_DIRECT_URL }
"#,
        )
        .unwrap();
        let targets = crate::stack::remote_xata_targets(&config).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].organization, "acme");
        assert_eq!(targets[0].database, "prj_demo");
        assert_eq!(targets[0].base_branches, ["preprod", "release"]);

        let repobox_core::config::RemoteServiceConfig::Xata { project, .. } =
            &mut config.services.get_mut("replica").unwrap().remote
        else {
            unreachable!()
        };
        *project = "prj_other".to_owned();
        let targets = crate::stack::remote_xata_targets(&config).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].database, "prj_demo");
        assert_eq!(targets[1].database, "prj_other");

        let factory = CountingRemoteFactory::new(false, "");
        let repository = tempfile::tempdir().unwrap();
        let local = Box::pin(stack_command_with_factory(
            &Cli {
                dry_run: false,
                json: false,
                yes: false,
                no_input: true,
                repo: None,
                color: ColorChoice::Never,
                command: None,
            },
            &Output::new(false, ColorChoice::Never),
            repository.path(),
            StackCommand::List(StackListArgs {
                environment: EnvironmentSelector::default(),
                remote: false,
            }),
            &OperationCancellation::default(),
            &factory,
        ))
        .await;
        assert_eq!(local.unwrap_err().code, "workspace_manifest_not_found");
        assert_eq!(factory.credential_loads.load(Ordering::SeqCst), 0);
        assert_eq!(factory.provider_calls.load(Ordering::SeqCst), 0);
        assert_eq!(factory.network_reads.load(Ordering::SeqCst), 0);
        assert_eq!(factory.deletes.load(Ordering::SeqCst), 0);

        for (label, dry_run, yes, no_input, interactive, response, expected) in [
            ("yes", false, true, true, false, "", Ok(())),
            ("dry_run", true, false, true, false, "", Ok(())),
            (
                "no_input",
                false,
                false,
                true,
                true,
                "yes",
                Err("confirmation_required"),
            ),
            (
                "non_tty",
                false,
                false,
                false,
                false,
                "yes",
                Err("confirmation_required"),
            ),
            ("interactive_yes", false, false, false, true, "yes", Ok(())),
            (
                "interactive_decline",
                false,
                false,
                false,
                true,
                "no",
                Err("operation_canceled"),
            ),
        ] {
            let decision_cli = Cli {
                dry_run,
                json: false,
                yes,
                no_input,
                repo: None,
                color: ColorChoice::Never,
                command: None,
            };
            let result = confirm_with(&decision_cli, "confirm?", interactive, || {
                Ok(response.to_owned())
            });
            match expected {
                Ok(()) => assert!(result.is_ok(), "approval row {label}"),
                Err(code) => assert_eq!(result.unwrap_err().code, code, "approval row {label}"),
            }
        }

        fs::write(
            repository
                .path()
                .join(repobox_core::config::CONFIG_FILE_NAME),
            r#"
version: 1
project: { id: 018f2c9a-1234-7123-8123-123456789abc, name: demo }
runtime: { driver: native, native: { command: ["true"] } }
services:
  db:
    kind: postgres
    primary: true
    local: {}
    remote: { provider: xata, organization: acme, project: prj_demo, base_branch: preprod }
    env: { pooled: DATABASE_URL, direct: DIRECT_DATABASE_URL }
"#,
        )
        .unwrap();

        for (dry_run, yes) in [(false, true), (true, false)] {
            let allowed = CountingRemoteFactory::new(false, "");
            let result = Box::pin(stack_command_with_factory(
                &Cli {
                    dry_run,
                    json: false,
                    yes,
                    no_input: true,
                    repo: None,
                    color: ColorChoice::Never,
                    command: None,
                },
                &Output::new(false, ColorChoice::Never),
                repository.path(),
                StackCommand::Prune(StackPruneArgs {
                    older_than: Some("72h".to_owned()),
                }),
                &OperationCancellation::default(),
                &allowed,
            ))
            .await;
            assert!(result.is_ok());
            assert_eq!(allowed.credential_loads.load(Ordering::SeqCst), 1);
            assert_eq!(allowed.provider_calls.load(Ordering::SeqCst), 1);
            assert!(allowed.network_reads.load(Ordering::SeqCst) > 0);
            assert!(allowed.stamp_reads.load(Ordering::SeqCst) > 0);
            assert_eq!(
                allowed.deletes.load(Ordering::SeqCst),
                usize::from(!dry_run)
            );
        }

        for manifest in [
            r#"
version: 1
project: { id: 018f2c9a-1234-7123-8123-123456789abc, name: demo }
runtime: { driver: native, native: { command: ["true"] } }
services:
  db:
    kind: postgres
    primary: true
    local: {}
    remote: { provider: planetscale, organization: acme, database: demo, base_branch: main }
    env: { pooled: DATABASE_URL, direct: DIRECT_DATABASE_URL }
"#,
            r#"
version: 1
project: { id: 018f2c9a-1234-7123-8123-123456789abc, name: demo }
runtime: { driver: native, native: { command: ["true"] } }
services:
  xata:
    kind: postgres
    primary: true
    local: {}
    remote: { provider: xata, organization: acme, project: prj_demo, base_branch: preprod }
    env: { pooled: DATABASE_URL, direct: DIRECT_DATABASE_URL }
  planetscale:
    kind: postgres
    primary: false
    local: {}
    remote: { provider: planetscale, organization: acme, database: demo, base_branch: main }
    env: { pooled: OTHER_URL, direct: OTHER_DIRECT_URL }
"#,
        ] {
            fs::write(
                repository
                    .path()
                    .join(repobox_core::config::CONFIG_FILE_NAME),
                manifest,
            )
            .unwrap();
            // Pinned absent: with a Modal credential this listing answers on
            // the hosted surface instead (issue #252), which is asserted
            // separately. What this loop is about is that a non-Xata remote is
            // refused before any credential is loaded.
            let refused = CountingRemoteFactory::new(false, "").without_modal_credentials();
            let error = Box::pin(stack_command_with_factory(
                &Cli {
                    dry_run: true,
                    json: false,
                    yes: false,
                    no_input: true,
                    repo: None,
                    color: ColorChoice::Never,
                    command: None,
                },
                &Output::new(false, ColorChoice::Never),
                repository.path(),
                StackCommand::List(StackListArgs {
                    environment: EnvironmentSelector::default(),
                    remote: true,
                }),
                &OperationCancellation::default(),
                &refused,
            ))
            .await
            .unwrap_err();
            assert_eq!(error.code, "provider_operation_unsupported");
            assert_eq!(refused.credential_loads.load(Ordering::SeqCst), 0);
            assert_eq!(refused.provider_calls.load(Ordering::SeqCst), 0);
            assert_eq!(refused.network_reads.load(Ordering::SeqCst), 0);
            assert_eq!(refused.deletes.load(Ordering::SeqCst), 0);

            // The same non-Xata remote with a Modal credential: the hosted
            // surface answers on its own and the refusal travels on the
            // envelope as `xata_unavailable`, still without loading a
            // credential or touching the provider.
            let hosted = CountingRemoteFactory::new(false, "");
            list_remote_workspace_checkout(repository.path(), &hosted)
                .await
                .unwrap();
            assert_eq!(hosted.credential_loads.load(Ordering::SeqCst), 0);
            assert_eq!(hosted.provider_calls.load(Ordering::SeqCst), 0);
            assert_eq!(hosted.network_reads.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn prune_approval_precedes_remote_dependency_activity() {
        let cli = Cli {
            dry_run: false,
            json: false,
            yes: false,
            no_input: true,
            repo: None,
            color: ColorChoice::Never,
            command: None,
        };
        let factory = CountingRemoteFactory::new(false, "");
        let repository = tempfile::tempdir().unwrap();
        let result = Box::pin(stack_command_with_factory(
            &cli,
            &Output::new(false, ColorChoice::Never),
            repository.path(),
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            &OperationCancellation::default(),
            &factory,
        ))
        .await;
        assert_eq!(result.unwrap_err().code, "confirmation_required");
        assert_eq!(factory.credential_loads.load(Ordering::SeqCst), 0);
        assert_eq!(factory.provider_calls.load(Ordering::SeqCst), 0);
        assert_eq!(factory.network_reads.load(Ordering::SeqCst), 0);
        assert_eq!(factory.deletes.load(Ordering::SeqCst), 0);

        fs::write(
            repository
                .path()
                .join(repobox_core::config::CONFIG_FILE_NAME),
            r#"
version: 1
project: { id: 018f2c9a-1234-7123-8123-123456789abc, name: demo }
runtime: { driver: native, native: { command: ["true"] } }
services:
  db:
    kind: postgres
    primary: true
    local: {}
    remote: { provider: xata, organization: acme, project: prj_demo, base_branch: preprod }
    env: { pooled: DATABASE_URL, direct: DIRECT_DATABASE_URL }
"#,
        )
        .unwrap();

        for (dry_run, yes, no_input, interactive, response, expected_code) in [
            (false, true, true, false, "", None),
            (true, false, true, false, "", None),
            (
                false,
                false,
                true,
                true,
                "yes",
                Some("confirmation_required"),
            ),
            (
                false,
                false,
                false,
                false,
                "yes",
                Some("confirmation_required"),
            ),
            (false, false, false, true, "yes", None),
            (false, false, false, true, "no", Some("operation_canceled")),
        ] {
            let decision_cli = Cli {
                dry_run,
                json: false,
                yes,
                no_input,
                repo: None,
                color: ColorChoice::Never,
                command: None,
            };
            let routed = CountingRemoteFactory::new(interactive, response);
            let decision = Box::pin(stack_command_with_factory(
                &decision_cli,
                &Output::new(false, ColorChoice::Never),
                repository.path(),
                StackCommand::Prune(StackPruneArgs {
                    older_than: Some("72h".to_owned()),
                }),
                &OperationCancellation::default(),
                &routed,
            ))
            .await;
            if let Some(code) = expected_code {
                assert_eq!(decision.unwrap_err().code, code);
                assert_eq!(routed.credential_loads.load(Ordering::SeqCst), 0);
                assert_eq!(routed.provider_calls.load(Ordering::SeqCst), 0);
                assert_eq!(routed.network_reads.load(Ordering::SeqCst), 0);
                assert_eq!(routed.stamp_reads.load(Ordering::SeqCst), 0);
                assert_eq!(routed.deletes.load(Ordering::SeqCst), 0);
            } else {
                assert!(decision.is_ok());
                assert_eq!(routed.credential_loads.load(Ordering::SeqCst), 1);
                assert_eq!(routed.provider_calls.load(Ordering::SeqCst), 1);
                assert!(routed.network_reads.load(Ordering::SeqCst) > 0);
                assert!(routed.stamp_reads.load(Ordering::SeqCst) > 0);
                assert_eq!(routed.deletes.load(Ordering::SeqCst), usize::from(!dry_run));
            }
        }
    }

    const WORKSPACE_FIXTURE: &str =
        include_str!("../tests/fixtures/neura-workspace/repobox.workspace.yml");
    const FIXTURE_WORKSPACE_ID: &str = "0a6d2cb9-23ea-4b7f-a74f-70855a32e680";
    const FIXTURE_ORGANIZATION: &str = "4pki1d";
    const FIXTURE_DATABASE: &str = "prj_oqn12ctbsl58t7ovdg9l5ajomk";

    /// A legacy project whose Xata coordinates and identity anchor differ from
    /// the workspace fixture's in every field, so a precedence assertion cannot
    /// pass by accident.
    const LEGACY_PROJECT_CONFIG: &str = r#"
version: 1
project: { id: 018f2c9a-1234-7123-8123-123456789abc, name: demo }
runtime: { driver: native, native: { command: ["true"] } }
services:
  db:
    kind: postgres
    primary: true
    local: {}
    remote: { provider: xata, organization: acme, project: prj_demo, base_branch: preprod }
    env: { pooled: DATABASE_URL, direct: DIRECT_DATABASE_URL }
"#;

    fn workspace_only_checkout() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory
                .path()
                .join(repobox_core::workspace::WORKSPACE_FILE_NAME),
            WORKSPACE_FIXTURE,
        )
        .unwrap();
        directory
    }

    fn write_legacy_config(repository: &Path) {
        fs::write(
            repository.join(repobox_core::config::CONFIG_FILE_NAME),
            LEGACY_PROJECT_CONFIG,
        )
        .unwrap();
    }

    #[test]
    fn remote_registry_reads_targets_and_the_identity_anchor_from_the_workspace_manifest() {
        let repository = workspace_only_checkout();
        let context = super::RemoteRegistryContext::load(repository.path()).unwrap();

        assert_eq!(
            context.project_id(),
            Uuid::parse_str(FIXTURE_WORKSPACE_ID).unwrap()
        );
        let targets = context.targets().unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].organization, FIXTURE_ORGANIZATION);
        assert_eq!(targets[0].database, FIXTURE_DATABASE);
        assert_eq!(targets[0].base_branches, ["preprod"]);
    }

    #[test]
    fn remote_registry_falls_back_to_the_legacy_project_when_no_workspace_manifest_exists() {
        let repository = tempfile::tempdir().unwrap();
        assert_eq!(
            super::RemoteRegistryContext::load(repository.path())
                .err()
                .unwrap()
                .code,
            "config_not_found"
        );

        write_legacy_config(repository.path());
        let context = super::RemoteRegistryContext::load(repository.path()).unwrap();
        assert_eq!(
            context.project_id(),
            Uuid::parse_str("018f2c9a-1234-7123-8123-123456789abc").unwrap()
        );
        let targets = context.targets().unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].organization, "acme");
        assert_eq!(targets[0].database, "prj_demo");
    }

    #[test]
    fn the_workspace_manifest_outranks_a_legacy_project_config_beside_it() {
        let repository = workspace_only_checkout();
        write_legacy_config(repository.path());

        let context = super::RemoteRegistryContext::load(repository.path()).unwrap();
        assert_eq!(
            context.project_id(),
            Uuid::parse_str(FIXTURE_WORKSPACE_ID).unwrap()
        );
        let targets = context.targets().unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].organization, FIXTURE_ORGANIZATION);
        assert_eq!(targets[0].database, FIXTURE_DATABASE);
    }

    #[test]
    fn a_broken_workspace_manifest_never_degrades_into_a_missing_project_config() {
        for (label, manifest) in [
            ("unparseable", "version: 1\nworkspace: {\n".to_owned()),
            (
                "non_xata_branch_descriptor",
                WORKSPACE_FIXTURE.replace(
                    "    branch:\n      provider: xata\n",
                    "    branch:\n      provider: planetscale\n",
                ),
            ),
            (
                "branch_descriptor_missing_a_required_field",
                WORKSPACE_FIXTURE.replace("    branch:\n      provider: xata\n", "    branch:\n"),
            ),
        ] {
            let repository = tempfile::tempdir().unwrap();
            fs::write(
                repository
                    .path()
                    .join(repobox_core::workspace::WORKSPACE_FILE_NAME),
                &manifest,
            )
            .unwrap();
            // A usable legacy project sits beside the broken manifest: the
            // error has to name the manifest rather than quietly reaping the
            // wrong Xata database.
            write_legacy_config(repository.path());
            assert_eq!(
                super::RemoteRegistryContext::load(repository.path())
                    .err()
                    .unwrap()
                    .code,
                "workspace_manifest_invalid",
                "manifest {label}"
            );
        }
    }

    #[test]
    fn a_workspace_manifest_without_a_branch_descriptor_names_the_missing_descriptor() {
        let repository = tempfile::tempdir().unwrap();
        // Anchored on structure, not on the fixture's cosmetic spacing: the
        // fixture tracks platform's committed manifest, whose alignment inside
        // `state.postgres` is free to change without touching this contract.
        let start = WORKSPACE_FIXTURE
            .find("    branch:\n      provider: xata\n")
            .expect("fixture declares a Xata branch descriptor");
        let end = start
            + WORKSPACE_FIXTURE[start..]
                .find("\n    local:")
                .expect("a local descriptor follows the branch descriptor")
            + 1;
        let mut manifest = WORKSPACE_FIXTURE.to_owned();
        manifest.replace_range(start..end, "");
        fs::write(
            repository
                .path()
                .join(repobox_core::workspace::WORKSPACE_FILE_NAME),
            &manifest,
        )
        .unwrap();
        write_legacy_config(repository.path());

        assert_eq!(
            super::RemoteRegistryContext::load(repository.path())
                .err()
                .unwrap()
                .code,
            "workspace_branch_xata_invalid"
        );
    }

    async fn prune_workspace_checkout(
        repository: &Path,
        dry_run: bool,
        factory: &CountingRemoteFactory,
    ) -> repobox_core::Result<()> {
        remote_command(
            repository,
            dry_run,
            StackCommand::Prune(StackPruneArgs {
                older_than: Some("72h".to_owned()),
            }),
            factory,
        )
        .await
    }

    async fn list_remote_workspace_checkout(
        repository: &Path,
        factory: &CountingRemoteFactory,
    ) -> repobox_core::Result<()> {
        remote_command(
            repository,
            false,
            StackCommand::List(StackListArgs {
                environment: EnvironmentSelector::default(),
                remote: true,
            }),
            factory,
        )
        .await
    }

    async fn remote_command(
        repository: &Path,
        dry_run: bool,
        command: StackCommand,
        factory: &CountingRemoteFactory,
    ) -> repobox_core::Result<()> {
        Box::pin(stack_command_with_factory(
            &Cli {
                dry_run,
                json: false,
                yes: true,
                no_input: true,
                repo: None,
                color: ColorChoice::Never,
                command: None,
            },
            &Output::new(false, ColorChoice::Never),
            repository,
            command,
            &OperationCancellation::default(),
            factory,
        ))
        .await
    }

    /// Issue #252's matrix on the surface that can only be driven through the
    /// factory seam: what each posture reaches on the *Xata* half.
    ///
    /// The Modal-only postures are proved end to end against real records and
    /// the stub sidecar in `tests/remote_provider_postures.rs`; what those
    /// cannot show is that a skipped Modal half leaves the Xata half selecting
    /// and deleting exactly what it always did, which is the guard invariant
    /// this test exists for.
    #[tokio::test]
    async fn each_credential_posture_reaches_exactly_the_surfaces_its_credentials_reach() {
        let repository = workspace_only_checkout();

        let both = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID);
        prune_workspace_checkout(repository.path(), false, &both)
            .await
            .unwrap();

        let xata_only = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID).without_modal_credentials();
        prune_workspace_checkout(repository.path(), false, &xata_only)
            .await
            .unwrap();
        assert_eq!(
            xata_only.deletes.load(Ordering::SeqCst),
            both.deletes.load(Ordering::SeqCst),
            "skipping the hosted half must not change what the Xata half reaps"
        );
        assert_eq!(
            *xata_only.listed_targets.lock().unwrap(),
            *both.listed_targets.lock().unwrap(),
            "nor which targets it walks"
        );
        assert_eq!(xata_only.deletes.load(Ordering::SeqCst), 1);

        let modal_only = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID).without_a_xata_key();
        prune_workspace_checkout(repository.path(), false, &modal_only)
            .await
            .unwrap();
        assert_eq!(
            modal_only.network_reads.load(Ordering::SeqCst),
            0,
            "a surface whose credential is absent is never consulted"
        );
        assert_eq!(modal_only.deletes.load(Ordering::SeqCst), 0);

        let neither = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID)
            .without_a_xata_key()
            .without_modal_credentials();
        let refusal = prune_workspace_checkout(repository.path(), false, &neither)
            .await
            .unwrap_err();
        assert_eq!(
            refusal.code,
            crate::remote_credentials::XATA_API_KEY_MISSING,
            "a posture carrying neither credential refuses exactly as it always did"
        );
        assert_eq!(refusal.kind, ErrorKind::Authentication);
    }

    /// The same matrix on `stack list --remote`, which is what #252 reports:
    /// with a Modal credential the listing answers, without one it refuses.
    #[tokio::test]
    async fn a_remote_listing_answers_on_the_provider_whose_credential_is_present() {
        let repository = workspace_only_checkout();

        let modal_only = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID).without_a_xata_key();
        list_remote_workspace_checkout(repository.path(), &modal_only)
            .await
            .unwrap();
        assert_eq!(modal_only.network_reads.load(Ordering::SeqCst), 0);

        let neither = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID)
            .without_a_xata_key()
            .without_modal_credentials();
        assert_eq!(
            list_remote_workspace_checkout(repository.path(), &neither)
                .await
                .unwrap_err()
                .code,
            crate::remote_credentials::XATA_API_KEY_MISSING,
        );
    }

    /// Presence is not validity. A credential that is present and will not load
    /// is a failure an operator has to see, and no per-provider skip may widen
    /// to cover it — on either surface.
    #[tokio::test]
    async fn a_xata_credential_that_will_not_load_is_still_raised_as_itself() {
        let repository = workspace_only_checkout();

        let listing = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID).with_an_unloadable_xata_key();
        assert_eq!(
            list_remote_workspace_checkout(repository.path(), &listing)
                .await
                .unwrap_err()
                .code,
            "database_credential_invalid"
        );

        let prune = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID).with_an_unloadable_xata_key();
        assert_eq!(
            prune_workspace_checkout(repository.path(), false, &prune)
                .await
                .unwrap_err()
                .code,
            "database_credential_invalid"
        );
    }

    fn workspace_sandbox_factory(project_id: &str) -> CountingRemoteFactory {
        CountingRemoteFactory::with_sandbox(
            false,
            "",
            RemoteSandboxFixture {
                project_id: Uuid::parse_str(project_id).unwrap(),
                organization: FIXTURE_ORGANIZATION,
                database: FIXTURE_DATABASE,
            },
        )
    }

    #[tokio::test]
    async fn prune_walks_the_workspace_manifest_target_without_any_project_config() {
        let repository = workspace_only_checkout();

        for dry_run in [true, false] {
            let factory = workspace_sandbox_factory(FIXTURE_WORKSPACE_ID);
            prune_workspace_checkout(repository.path(), dry_run, &factory)
                .await
                .unwrap();

            assert_eq!(
                *factory.listed_targets.lock().unwrap(),
                [format!("{FIXTURE_ORGANIZATION}/{FIXTURE_DATABASE}")],
                "dry_run {dry_run}"
            );
            assert_eq!(factory.provider_calls.load(Ordering::SeqCst), 1);
            assert!(factory.stamp_reads.load(Ordering::SeqCst) > 0);
            assert_eq!(
                factory.deletes.load(Ordering::SeqCst),
                usize::from(!dry_run)
            );
        }
    }

    #[tokio::test]
    async fn a_workspace_sandbox_stamped_with_a_foreign_project_is_never_reaped() {
        let repository = workspace_only_checkout();
        // Coordinates and age still qualify; only the anchor the stamp carries
        // differs, which is what anchoring on a `.repobox.yml` project id
        // instead of `workspace.id` would produce.
        let factory = workspace_sandbox_factory("018f2c9a-1234-7123-8123-123456789abc");

        prune_workspace_checkout(repository.path(), false, &factory)
            .await
            .unwrap();

        assert!(factory.stamp_reads.load(Ordering::SeqCst) > 0);
        assert_eq!(factory.deletes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn mixed_remote_providers_fail_closed() {
        let config = RepoboxConfig::from_yaml(
            r#"
version: 1
project:
  id: 018f2c9a-1234-7123-8123-123456789abc
  name: demo
runtime:
  driver: native
  native:
    command: ["true"]
services:
  primary:
    kind: postgres
    primary: true
    local: {}
    remote:
      provider: planetscale
      organization: acme
      database: demo
      base_branch: main
    env:
      pooled: DATABASE_URL
      direct: DIRECT_DATABASE_URL
  analytics:
    kind: postgres
    primary: false
    local: {}
    remote:
      provider: xata
      organization: repobox-sandbox
      project: prj_analytics
    env:
      pooled: ANALYTICS_DATABASE_URL
      direct: ANALYTICS_DIRECT_DATABASE_URL
"#,
        )
        .unwrap();

        let Err(error) = planning_provider(&config) else {
            panic!("mixed providers must be rejected");
        };
        assert_eq!(error.code, "mixed_database_providers_unsupported");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert!(error.suggestion.is_some());
    }

    #[test]
    fn inconsistent_xata_defaults_fail_before_provider_construction() {
        let config = RepoboxConfig::from_yaml(
            r#"
version: 1
project:
  id: 018f2c9a-1234-7123-8123-123456789abc
  name: demo
runtime:
  driver: native
  native:
    command: ["true"]
services:
  primary:
    kind: postgres
    primary: true
    local: {}
    remote:
      provider: xata
      organization: repobox-sandbox
      project: prj_primary
      replicas: 1
    env:
      pooled: DATABASE_URL
      direct: DIRECT_DATABASE_URL
  analytics:
    kind: postgres
    primary: false
    local: {}
    remote:
      provider: xata
      organization: repobox-sandbox
      project: prj_analytics
      replicas: 2
    env:
      pooled: ANALYTICS_DATABASE_URL
      direct: ANALYTICS_DIRECT_DATABASE_URL
"#,
        )
        .unwrap();

        let Err(error) = planning_provider(&config) else {
            panic!("inconsistent Xata defaults must be rejected");
        };
        assert_eq!(error.code, "xata_provider_defaults_mismatch");
        assert_eq!(error.kind, ErrorKind::Usage);
        assert!(error.suggestion.is_some());
    }

    #[test]
    fn interrupted_compose_stop_failure_reports_residual_services() {
        let cancellation = OperationCancellation::default();
        cancellation.cancel();
        let error = finish_compose_shutdown(
            Ok(()),
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "compose_stop_failed",
                "Docker daemon stopped responding",
            )
            .with_request_id("stop-request")),
            &cancellation,
            "feature-branch",
        )
        .unwrap_err();

        assert_eq!(error.code, "operation_interrupted_cleanup_incomplete");
        assert!(error.message.contains("feature-branch"));
        assert!(
            error
                .message
                .contains("Compose services may remain running")
        );
        assert!(error.message.contains("compose_stop_failed"));
        assert!(error.message.contains("Docker daemon stopped responding"));
        assert_eq!(error.request_id.as_deref(), Some("stop-request"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_unix_connect_does_not_change_process_cwd() {
        let directory = tempfile::tempdir().unwrap();
        let original = std::env::current_dir().unwrap();
        let name = "native-cwd.sock";
        let listener = super::bind_native_unix_listener(directory.path(), name).unwrap();
        let accept = tokio::spawn(async move {
            loop {
                if listener.accept().await.is_err() {
                    break;
                }
            }
        });
        let parent = directory.path().to_path_buf();
        let mut joins = Vec::new();
        for _ in 0..8 {
            let parent = parent.clone();
            joins.push(tokio::spawn(async move {
                super::connect_native_unix_endpoint(&parent, name).await
            }));
        }
        for join in joins {
            join.await.unwrap().expect("concurrent native connect");
        }
        assert_eq!(
            std::env::current_dir().unwrap(),
            original,
            "native connect mutated the process current directory"
        );
        accept.abort();
    }

    #[test]
    fn completed_child_exit_code_maps_wait_status_and_signals() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            super::completed_child_exit_code(std::process::ExitStatus::from_raw(7 << 8)),
            7
        );
        assert_eq!(
            super::completed_child_exit_code(std::process::ExitStatus::from_raw(
                nix::libc::SIGTERM
            )),
            128 + 15
        );
    }
}
