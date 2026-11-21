use std::path::PathBuf;

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use repobox_core::runtime_selector::RuntimeSelector;

/// Clap value parser for `--runtime`.
///
/// `RuntimeSelector` lives in `repobox-core` because the manifest's
/// `runtime.default` deserializes into the same type, and core does not depend
/// on clap. Enumerating the tokens here still gives `--runtime bogus` a clap
/// error that lists every valid value, and `--help` its possible-value set.
fn runtime_selector_parser() -> impl TypedValueParser<Value = RuntimeSelector> {
    PossibleValuesParser::new(RuntimeSelector::TOKENS).map(|token| {
        RuntimeSelector::from_token(&token).expect("clap only yields a listed runtime token")
    })
}

#[derive(Clone, Debug, Parser)]
#[command(
    name = "repobox",
    version = env!("REPOBOX_VERSION"),
    about = "Persistent, branch-scoped development environments",
    long_about = "Repobox keeps application processes local while moving stateful services into persistent, branch-scoped remote environments. Every command is scriptable; add --json for stable machine-readable output.",
    disable_help_subcommand = true,
    after_help = "QUICK START:\n  repobox auth login\n  cd <repository>\n  repobox run\n  repobox stack up --local web\n\nAGENT START:\n  repobox agent-context --json\n  repobox config detect --json --no-input\n  repobox run --yes --json --no-input --no-tui\n\n`agent-context` reports whether the configured runtime supports `--detach`.\n\nRun `repobox help <topic>` for workflows: setup, agents, data, connections, environments, config, exit-codes, stack."
)]
pub struct Cli {
    /// Emit stable JSON (or JSONL for streaming commands).
    #[arg(long, global = true)]
    pub json: bool,

    /// Print mutations without executing them.
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Approve required confirmations; mandatory for non-interactive mutations.
    #[arg(long, short = 'y', global = true)]
    pub yes: bool,

    /// Never prompt or open a TUI; explicitly piped stdin remains available.
    #[arg(long, global = true)]
    pub no_input: bool,

    /// Repository to operate on. Defaults to the current directory.
    #[arg(long, global = true, value_name = "PATH")]
    pub repo: Option<PathBuf>,

    /// Terminal color behavior.
    #[arg(long, global = true, default_value = "auto")]
    pub color: ColorChoice,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Debug, Subcommand)]
pub enum Command {
    /// Detect a repository and create .repobox.yml, or scaffold a workspace manifest.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox init\n  repobox init --organization acme --database db=my-app --yes\n  repobox init --runtime native --organization acme -- node server.js\n  repobox init --workspace"
    )]
    Init(InitArgs),

    /// Provision the current data environment and start local services.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox run\n  repobox run --detach\n  repobox run --environment feature/demo --detach --create-backup --wait --yes --json --no-input"
    )]
    Run(RunArgs),

    /// Stop local services started by Repobox.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stop\n  repobox stop --environment feature/demo --json"
    )]
    Stop(EnvironmentSelector),

    /// Replace an environment's databases from the latest base backups.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox pull\n  repobox pull --database db --create-backup --yes\n  repobox pull --environment feature/demo --dry-run --json"
    )]
    Pull(PullArgs),

    /// Show local runtime and remote environment state.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox status\n  repobox status --environment feature/demo --json"
    )]
    Status(EnvironmentSelector),

    /// Stream service logs.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox logs --follow\n  repobox logs web --tail 50 --json"
    )]
    Logs(LogsArgs),

    /// Compose a preprod-anchored sandbox stack from per-service bindings.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox stack up --local web --json\n  repobox stack status --json\n  repobox stack down --yes"
    )]
    Stack(StackCommand),

    /// Drive a persistent browser in an existing Daytona sandbox.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox browser open --preset laptop --json\n  repobox browser exec bs_UUID -- snapshot"
    )]
    Browser(crate::browser_cli::BrowserCommand),

    /// Capture, download, and publish browser evidence to an explicit PR.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox evidence start --session bs_UUID --json\n  repobox evidence publish ev_UUID --pr https://github.com/acme/app/pull/42 --json"
    )]
    Evidence(crate::browser_cli::EvidenceCommand),

    /// Authenticate with infrastructure providers.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox auth login\n  repobox auth status --json"
    )]
    Auth(AuthCommand),

    /// Create, inspect, and remove data environments.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox env list --json\n  repobox env create feature/demo --yes"
    )]
    Env(EnvCommand),

    /// Inspect and control local services.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox service list --json\n  repobox service logs web --follow"
    )]
    Service(ServiceCommand),

    /// Inspect and resume durable operations.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox job view latest --json\n  repobox job resume 018f6f4e-7040-7000-8000-000000000001"
    )]
    Job(JobCommand),

    /// Detect, validate, and update repository configuration.
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox config detect --json\n  repobox config validate\n  repobox config validate repobox.workspace.yml"
    )]
    Config(ConfigCommand),

    /// Inspect local telemetry preference (no events are sent in v0.1).
    #[command(
        subcommand,
        after_long_help = "EXAMPLES:\n  repobox telemetry status --json\n  repobox telemetry disable"
    )]
    Telemetry(TelemetryCommand),

    /// Check for a newer Repobox release and print the exact upgrade command.
    #[command(after_long_help = "EXAMPLES:\n  repobox update --check --json\n  repobox update")]
    Update(UpdateArgs),

    /// Check dependencies, authentication, configuration, and connectivity.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox doctor --json\n  repobox doctor --online --json"
    )]
    Doctor(DoctorArgs),

    /// Generate shell completion source.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox completion zsh > ~/.zfunc/_repobox\n  repobox completion fish > ~/.config/fish/completions/repobox.fish"
    )]
    Completion(CompletionArgs),

    /// Describe commands and project state for an LLM caller.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox agent-context --json\n  repobox agent-context --schemas --json"
    )]
    AgentContext(AgentContextArgs),

    /// Explain a Repobox workflow or contract.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox help agents\n  repobox help exit-codes --json"
    )]
    Help(HelpArgs),
}

#[derive(Clone, Debug, Args)]
pub struct InitArgs {
    /// Runtime to configure.
    #[arg(long, default_value = "auto")]
    pub runtime: InitRuntime,

    /// `PlanetScale` organization name.
    #[arg(long, env = "REPOBOX_PLANETSCALE_ORG")]
    pub organization: Option<String>,

    /// Map a detected service to a `PlanetScale` database (SERVICE=DATABASE).
    #[arg(long, value_name = "SERVICE=DATABASE", action = ArgAction::Append)]
    pub database: Vec<String>,

    /// How a new remote database should be initialized.
    #[arg(long, default_value = "empty")]
    pub data: BootstrapChoice,

    /// Replace an existing `.repobox.yml` or `repobox.workspace.yml`.
    #[arg(long)]
    pub force: bool,

    /// Scaffold `repobox.workspace.yml` instead of `.repobox.yml`.
    #[arg(long, conflicts_with_all = ["runtime", "database", "command"])]
    pub workspace: bool,

    /// Native command argv. Place after `--`.
    #[arg(last = true)]
    pub command: Vec<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum InitRuntime {
    Auto,
    Compose,
    Native,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum BootstrapChoice {
    Attach,
    Empty,
    Import,
}

#[derive(Clone, Debug, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Leave local services running after the command exits.
    #[arg(long)]
    pub detach: bool,

    /// Disable the full-screen interface and stream plain text.
    #[arg(long)]
    pub no_tui: bool,

    /// Create an immediate base backup if provisioning needs one.
    #[arg(long)]
    pub create_backup: bool,

    /// Wait for an in-progress base backup instead of failing fast.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Clone, Debug, Args)]
pub struct PullArgs {
    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Refresh only this configured database service. Repeatable.
    #[arg(long, value_name = "SERVICE", action = ArgAction::Append)]
    pub database: Vec<String>,

    /// Create an immediate base backup when no successful backup exists.
    #[arg(long)]
    pub create_backup: bool,

    /// Wait for an in-progress backup instead of failing fast.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Clone, Debug, Default, Args)]
pub struct EnvironmentSelector {
    /// Environment name. Defaults to `REPOBOX_ENV`, then the current Git branch.
    #[arg(long, short = 'e', env = "REPOBOX_ENV")]
    pub environment: Option<String>,
}

#[derive(Clone, Debug, Default, Args)]
pub struct StackDownArgs {
    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Clear a hosted launch record and its checkout lock even when the sandbox
    /// cannot be proven terminated. The sandbox may keep running until its TTL.
    #[arg(long)]
    pub force: bool,

    /// Delete the sandbox instead of stopping it, losing its filesystem.
    ///
    /// Only a runtime that *stops* on `down` has anything to opt out of: a
    /// stopped Daytona sandbox keeps its synced worktree, its built frontend
    /// bundle and its preview hostname, and the next `stack up` resumes it.
    #[arg(long)]
    pub delete: bool,
}

#[derive(Clone, Debug, Args)]
pub struct LogsArgs {
    /// Service name. Omit to show all services.
    pub service: Option<String>,

    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Continue streaming new log lines.
    #[arg(long, short = 'f')]
    pub follow: bool,

    /// Number of historical lines per service.
    #[arg(long, default_value_t = 200)]
    pub tail: usize,
}

// Parsed once per invocation and matched immediately, so the size of the
// `Up` variant costs nothing worth an indirection at every call site.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Subcommand)]
pub enum StackCommand {
    /// Resolve bindings and start the sandbox stack.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack up\n  repobox stack up --local web --local api --branch postgres\n  repobox stack up --image api --branch postgres --dry-run --json --no-input\n  repobox stack up --shared redis --share tailscale --detach --yes --json --no-input\n  repobox stack up --runtime modal --dry-run --json --no-input\n  repobox stack up --runtime local\n  repobox stack up --runtime daytona --frontend-root ../neura-frontend\n  repobox stack up --runtime daytona --harness-root ../neura-harness --data seed --scenario e2e-minimal\n\nTHREE ROOTS:\n  A platform stack is three checkouts. `--frontend-root PATH` and\n  `--harness-root PATH` name the other two; both are explicit and neither is\n  discovered. Each must be a git worktree that exists on this host, or the\n  launch is refused with `hosted_root_missing` (exit 2) naming the flag.\n  Without `--frontend-root` the existing cascade still applies:\n  NEURA_MODAL_FRONTEND_ROOT, then the manifest's `frontend` member, then\n  the `neura-frontend` sibling of the checkout. Without `--harness-root`\n  the sandbox installs `axon-harness` from its pinned tag.\n\nDAYTONA-ONLY FLAGS:\n  `--harness-root`, `--data seed`, `--scenario PACK`, `--public` and\n  `--snapshot NAME` apply to `--runtime daytona` only; any other runtime refuses them with\n  `hosted_operation_unsupported` (exit 2) rather than accepting and ignoring\n  them. `--public` is create-time and IRREVERSIBLE: a sandbox cannot be made\n  public later without deleting and recreating it. All five act. `--harness-root`\n  stages the harness worktree into /workspace/neura-harness and the sandbox\n  installs `axon-harness` from it; `--data seed` (the only data mode) loads a\n  deterministic scenario pack into the sandbox's empty database and\n  `--scenario PACK` names the pack (default e2e-minimal). `--data clone` and\n  `--data branch` were removed: no sandbox copies real tenant data. `--snapshot` selects the base snapshot. `--public` over an\n  environment that already holds a private sandbox is refused rather than\n  ignored, because a resume cannot change the posture.\n\nRUNTIME:\n  --runtime selects the whole-stack runtime: `local` (this host), `modal` or\n  `daytona` (one cloud sandbox per stack). Omitted, it takes the manifest's\n  `runtime.default` and then `local`, so a bare `stack up` in a checkout that\n  configures nothing never reaches for a cloud provider. `--hosted modal` is a\n  deprecated alias for `--runtime modal` and warns once per invocation; naming\n  two different runtimes is refused with `hosted_runtime_conflict` rather than\n  resolved by precedence. `--runtime daytona` needs DAYTONA_API_KEY in the\n  environment that runs repobox and is refused with `daytona_api_key_missing`\n  without it; it creates or resumes one sandbox per worktree, stages the\n  three host worktrees into it, boots the platform supervisor and waits for\n  the stack to serve before it exits 0. Use `repobox stack sync` to re-stage\n  the worktrees after later edits; it re-sends only what changed. The read\n  verbs -- status, url, logs, down -- take no --runtime; they dispatch on the\n  launch record's own provider."
    )]
    Up(StackUpArgs),
    /// Stop the sandbox stack and release its bindings.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack down\n  repobox stack down --environment feature/demo --yes --json\n  repobox stack down --force --json --no-input\n  repobox stack down --delete --yes --json\n\nSTOP VS DELETE:\n  `down` stops a Daytona sandbox and KEEPS its launch record: the filesystem,\n  the synced worktree and the stable preview hostname all survive, and the next\n  `stack up --runtime daytona` resumes the same sandbox. `--delete` removes it\n  instead and that is not reversible. A Modal sandbox has no stopped state, so\n  `down` always terminates it and `--delete` changes nothing there."
    )]
    Down(StackDownArgs),
    /// Show the resolved binding table and sandbox state.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack status\n  repobox stack status --environment feature/demo --json"
    )]
    Status(EnvironmentSelector),
    /// Print the resolved URL for a binding.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack url\n  repobox stack url web --json\n  repobox stack url --environment feature/demo --json --no-input\n  repobox stack url --expires 900 --header --json\n\nDAYTONA PREVIEW URLS:\n  A Daytona sandbox is PRIVATE by default: its stable hostname\n  `{port}-{sandboxId}.<proxy-domain>` answers 401 without a credential. So\n  every URL this command prints for one is a freshly minted SIGNED preview\n  URL, bound to ONE port and expiring after `--expires` seconds (default\n  3600, maximum 86400 -- Daytona's ceiling, not repobox's). A value outside\n  those bounds is refused with `hosted_preview_unavailable` rather than\n  clamped. The sandbox-wide preview token is never printed, stored or\n  logged: it also opens the web terminal and the toolbox API, so holding it\n  is holding a root shell.\n\n  Every signed URL is a CREDENTIAL for its lifetime. Treat `--json` output\n  accordingly. `previews[]` carries the stable `host` beside each\n  `signed_url`; on a sandbox created with `stack up --public` the bare host\n  is usable on its own and `token_scope` reports `none`.\n\n  `--header` prints the `X-Daytona-Skip-Preview-Warning: true` pair, which\n  suppresses the interstitial a browser sees on a first load.\n\n  A sandbox that is not running signs nothing and is refused with\n  `hosted_preview_unavailable`, because a URL for a port that is not\n  serving fails in a browser with no diagnosis.\n\nDESKTOP:\n  `--desktop` narrows the output to the noVNC desktop. It starts Daytona's\n  computer_use desktop if it is not already up, PROBES the port websockify\n  is really listening on, signs that one port, and prints\n  `<signed>/vnc.html?autoconnect=1&resize=remote`. The `/vnc.html` path is\n  not decoration: the preview root serves websockify's own directory\n  listing of the noVNC install tree.\n\n  `desktop_port_source` reports which rung answered -- `logs` (websockify's\n  startup line), `probe` (a listening socket named websockify or novnc), or\n  `default` (6080, and only because something is listening on it). A port\n  is never signed unless it was observed listening: with nothing listening\n  the command refuses with `hosted_desktop_port_unknown` naming the ports\n  that WERE, because a signed URL for a dead port fails in a browser with\n  no diagnosis. A computer_use surface that refuses outright is\n  `hosted_desktop_unavailable`."
    )]
    Url(StackUrlArgs),
    /// Run a command inside the resolved sandbox environment.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack exec -- pytest\n  repobox stack exec --environment feature/demo --json --no-input -- alembic current"
    )]
    Exec(StackExecArgs),
    /// List sandboxes known to this workspace.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack list\n  repobox stack list --remote --json\n\nREMOTE TARGETS:\n  `--remote` resolves its Xata organization and database from\n  `repobox.workspace.yml` (`state.postgres.branch`) whenever one is\n  discoverable at or above the working directory, and from `.repobox.yml`\n  otherwise. When both exist the workspace manifest wins, because sandbox\n  branches on those targets are stamped with its `workspace.id`.\n\nCREDENTIAL POSTURES:\n  `--remote` spans two providers and reports each on its own. With a Xata\n  key it lists the sandbox branches on the resolved target; with Modal\n  credentials -- MODAL_TOKEN_ID and MODAL_TOKEN_SECRET, or a ~/.modal.toml\n  profile -- it lists the hosted sandboxes recorded on THIS machine under\n  `hosted.sandboxes`. A provider whose credential is absent is named in\n  `skipped_providers`, by the variables that would have reached it, and the\n  other half still runs. Only a posture carrying NEITHER credential refuses\n  (exit 4). A checkout that configures no Xata registry at all is reported\n  the same way, with the refusal code under `xata_unavailable`."
    )]
    List(StackListArgs),
    /// Delete stale sandboxes.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack prune --dry-run --json\n  repobox stack prune --older-than 168h --yes\n\nREMOTE TARGETS:\n  Resolved from `repobox.workspace.yml` (`state.postgres.branch`) whenever one\n  is discoverable at or above the working directory, and from `.repobox.yml`\n  otherwise. When both exist the workspace manifest wins, because sandbox\n  branches on those targets are stamped with its `workspace.id` and only that\n  anchor can satisfy the identity gate.\n\nHOSTED MODAL:\n  Prune also reaps expired `--hosted modal` sandboxes recorded on THIS machine:\n  it terminates them through the sidecar, deletes their records, releases the\n  checkout locks those records named, and sweeps the secret bundles they\n  orphaned. Each record's own expiry decides — `expires_at`, or\n  `launched_at + ttl_seconds` when that cannot be read; `--older-than` is the\n  floor only for records naming no expiry at all, so prune never ends a sandbox\n  inside a TTL it can read (use `repobox stack down`). `--older-than` is still\n  REQUIRED, because the Xata half needs it: run `--older-than 0h` to reap the\n  hosted half under each record's own TTL. `--dry-run` lists without\n  terminating. The hosted registry is per-machine: a clean run here says nothing\n  about sandboxes another host launched on the same Modal account.\n\nCREDENTIAL POSTURES:\n  The two halves are gated separately. With no Xata key the hosted reap\n  still runs and the Xata half is reported in `skipped_providers` by the\n  variables that would have reached it; with no Modal credential --\n  MODAL_TOKEN_ID and MODAL_TOKEN_SECRET, or a ~/.modal.toml profile -- the\n  Xata half runs alone and the hosted half is reported skipped, having\n  reaped nothing. A skipped half never widens what the other one reaps.\n  Only a posture carrying NEITHER credential refuses (exit 4).\n  A checkout that configures no Xata registry at all is answered the same\n  way `stack list --remote` answers it: the hosted reap runs, the Xata\n  half is named in `skipped_providers` with the refusal code under\n  `xata_unavailable`, and a machine holding no hosted record reaps\n  nothing at exit 0 rather than refusing. With no Modal credential the reap\n  still runs: the backstop is never withheld for want of the other surface."
    )]
    Prune(StackPruneArgs),
    /// Re-stage the host worktrees into the running hosted sandbox.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack sync\n  repobox stack sync --restart\n  repobox stack sync --restart --runtime daytona --json --no-input\n  repobox stack sync --dry-run --json\n\nWHAT IT SENDS:\n  Each root is committed to a side object store without touching your\n  repository, bundled, uploaded and applied in the sandbox. A sandbox that\n  has the previous snapshot gets an INCREMENTAL bundle (~5 MiB across three\n  repositories); one that does not gets a standalone one (~46 MiB). If the\n  sandbox refuses the incremental bundle the standalone one is rebuilt and\n  retried once, reported as `retried_standalone` on `hosted_sync_applied`.\n  There is no `git clean` anywhere in the apply, so `.venv` and\n  `node_modules` inside the sandbox survive every sync.\n\nDAYTONA ONLY:\n  `--runtime` is optional and is checked against the launch record's own\n  provider; a Modal record is refused with `hosted_operation_unsupported`\n  (exit 2). A sandbox that is stopped or archived is refused with\n  `hosted_sandbox_stopped` (exit 1) -- run `repobox stack up --runtime\n  daytona` to resume it first. `--dry-run` reports the plan for every root\n  and makes no call into the sandbox at all.\n\nA SYNC DOES NOT MAKE AN EDIT LIVE:\n  It delivers bytes to the checkout. The frontend serves a production build\n  through `next start` and uvicorn runs without `--reload`, so NEITHER picks\n  up new source on its own. Pass `--restart` to restart the services whose\n  repository this sync actually changed -- the frontend root restarts the\n  frontend; the checkout or the harness worktree restarts the api and the\n  worker, which share one Python environment. Roots that were already at the\n  synced commit restart nothing, and the summary names what was restarted.\n  `--restart` with `--dry-run` plans and restarts nothing."
    )]
    Sync(StackSyncArgs),
    /// Stream logs for sandbox members.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack logs --follow\n  repobox stack logs web --tail 50 --json\n\nHOSTED MODAL SOURCES:\n  Under `--hosted modal` the argument names a log under the sandbox's\n  /tmp/neura-logs: alembic, api, branch-baseline, frontend,\n  frontend-build, minio, nginx, nginx-access, pg-restore, postgres,\n  rls-gate-post, seed, supervisor, temporal, temporal-worker,\n  tenant-probe-baseline, tenant-probe-post.\n  Manifest binding names map onto them (web -> frontend, blob -> minio,\n  worker -> temporal-worker, workflows -> temporal, gateway -> nginx), and\n  omitting the argument reads the supervisor log. Every line is redacted by\n  shape, which is not the same as by value: see docs/agent-contract.md."
    )]
    Logs(StackLogsArgs),
    /// Restart a sandbox member.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox stack restart web\n  repobox stack restart worker --json\n  repobox stack restart --runtime daytona --json --no-input\n  repobox stack restart frontend --runtime daytona\n\nWHY A RESTART EXISTS:\n  A sandbox serves a production Next build through `next start` and runs\n  uvicorn WITHOUT `--reload`. `repobox stack sync` therefore puts new source\n  on disk and changes nothing the sandbox is serving. This re-runs the build\n  and restarts the process, so a synced edit becomes visible without the\n  teardown-and-relaunch that throws away the warm database.\n\nDAYTONA SERVICES:\n  frontend (bun run build, then next start), api (uvicorn), worker\n  (neura-temporal-worker), or all -- api, then worker, then frontend.\n  Omitted, it restarts `all`, which means every service THIS BOOT started: a\n  composition that leaves one off is reported as skipped rather than failing.\n  `web` and `temporal-worker` are accepted as the names `stack status` and\n  `stack logs` print. After the restart the\n  readiness legs that service affects are re-run: /api-health for the api,\n  /api-health and /sign-in for the frontend. The worker binds no port and has\n  no leg -- read `repobox stack logs worker` for it.\n\n  NOT a relaunch: no `uv sync`, no `bun install`, no `alembic upgrade head`\n  and no re-seed. A change that needs a migration or a new dependency still\n  needs `stack down` then `stack up`. A sandbox whose RUNNING supervisor\n  predates the restart contract is refused with\n  `hosted_start_script_incompatible` (exit 2) -- updating the checkout does not\n  update it, and the remedy is one `stack up --runtime daytona`, which resumes\n  the sandbox rather than replacing it. And a service that does not come\n  back is `hosted_restart_failed` (exit 1), carrying the reason the\n  supervisor named.\n\nOTHER RUNTIMES:\n  A Modal record is refused with `hosted_restart_unsupported` (exit 2): a\n  Modal sandbox's entrypoint IS the sandbox, so replacing it means a new id\n  and new tunnels. With no hosted record the argument names a local Native or\n  Compose binding, as it always has."
    )]
    Restart(StackRestartArgs),
}

#[derive(Clone, Debug, Args)]
pub struct StackUpArgs {
    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Run SERVICE from local source. Repeatable.
    #[arg(long, value_name = "BINDING", value_delimiter = ',', action = ArgAction::Append)]
    pub local: Vec<String>,

    /// Bind SERVICE to the shared preprod deployment. Repeatable.
    #[arg(long, value_name = "BINDING", action = ArgAction::Append)]
    pub shared: Vec<String>,

    /// Branch SERVICE's data for this sandbox. Repeatable.
    #[arg(long, value_name = "BINDING", value_delimiter = ',', action = ArgAction::Append)]
    pub branch: Vec<String>,

    /// Whole-stack runtime. `local` runs the native and compose supervisors on
    /// this host; `modal` and `daytona` run one cloud sandbox per stack.
    /// Defaults to the manifest's `runtime.default`, else `local`. Not
    /// repeatable: one stack runs on exactly one runtime.
    #[arg(long, value_name = "RUNTIME", value_parser = runtime_selector_parser())]
    pub runtime: Option<RuntimeSelector>,

    /// Repeatable. Exact token `modal` is a DEPRECATED alias for
    /// `--runtime modal` (stripped after clap parse). Any other value is a
    /// binding name and, until P4 railway hosted bindings, fails closed with
    /// `hosted_runtime_required`.
    #[arg(long, value_name = "BINDING|modal", action = ArgAction::Append)]
    pub hosted: Vec<String>,

    /// Leave SERVICE out of the stack. Repeatable.
    #[arg(long, value_name = "BINDING", action = ArgAction::Append)]
    pub off: Vec<String>,

    /// Run SERVICE from preprod's pinned image. Repeatable.
    #[arg(long, value_name = "BINDING", action = ArgAction::Append)]
    pub image: Vec<String>,

    /// Grant shared Postgres app-role access for this invocation; requires confirmation.
    #[arg(long)]
    pub write: bool,

    /// Leave sandbox services running after the command exits. Under
    /// `--hosted modal` the sandbox is already detached, so this flag is a
    /// no-op: the launch still waits for the host-side readiness gate and
    /// still fails with `hosted_not_ready_timeout` if nothing ever serves.
    #[arg(long)]
    pub detach: bool,

    /// Disable the full-screen interface and stream plain text.
    #[arg(long)]
    pub no_tui: bool,

    /// Path to the `neura-frontend` worktree this launch stages. Explicit:
    /// there is no discovery beyond the existing fallbacks, which stay in
    /// place — `NEURA_MODAL_FRONTEND_ROOT`, then the manifest's `frontend`
    /// member, then the `neura-frontend` sibling of the checkout.
    #[arg(long, value_name = "PATH")]
    pub frontend_root: Option<PathBuf>,

    /// Path to the `neura-harness` worktree this launch stages, so the
    /// sandbox installs `axon-harness` from source instead of from its pinned
    /// tag. Daytona only. Explicit: absent means the pinned tag, which is a
    /// different stack rather than a defaulted one, so there is no discovery
    /// and no environment fallback.
    #[arg(long, value_name = "PATH")]
    pub harness_root: Option<PathBuf>,

    /// How the sandbox's Postgres is populated. `seed` is the only mode: an
    /// empty database loaded with a deterministic scenario pack (see
    /// `--scenario`). Daytona only. Defaults to `seed`. `clone` and `branch`
    /// were removed and are refused at parse time.
    #[arg(long, value_name = "MODE", value_parser = parse_hosted_data_mode)]
    pub data: Option<HostedDataMode>,

    /// Scenario pack the `seed` data mode loads into the sandbox's empty
    /// database through `neura-admin scenario load` (platform spec 045).
    /// Daytona only, `--data seed` only. Absent means the checkout's default,
    /// `e2e-minimal`.
    #[arg(long, value_name = "PACK")]
    pub scenario: Option<String>,

    /// Create the sandbox with public preview URLs, reachable without a
    /// preview token. Daytona only. This is a CREATE-TIME and IRREVERSIBLE
    /// choice: a sandbox cannot be made public afterwards without deleting and
    /// recreating it, so a launch that omits this flag and wants it later pays
    /// for a new sandbox.
    #[arg(long)]
    pub public: bool,

    /// Do not start the sandbox's noVNC desktop. Daytona only. The desktop is
    /// on by default: it costs a few seconds after the stack is already
    /// serving, it is what makes a browser-driven check possible against a
    /// private sandbox, and a launch that refused it would be a second
    /// command to remember. It never fails a launch -- a desktop that will not
    /// start is reported and the stack stays up.
    #[arg(long)]
    pub no_desktop: bool,

    /// Base snapshot to create the sandbox from, overriding
    /// `REPOBOX_DAYTONA_SNAPSHOT` and the built-in default. Daytona only.
    #[arg(long, value_name = "NAME")]
    pub snapshot: Option<String>,

    /// Expose the sandbox through a sharing backend.
    #[arg(long, value_name = "MODE")]
    pub share: Option<ShareMode>,
}

/// How a hosted sandbox's Postgres is populated.
///
/// One mode. `clone` (a restored preprod dump) and `branch` (a fork of the
/// shared Xata environment) both put real tenant rows in a sandbox and were
/// removed; [`parse_hosted_data_mode`] refuses them by name so an old
/// invocation learns the replacement instead of a bare "invalid value".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostedDataMode {
    /// An empty database loaded with a deterministic scenario pack.
    Seed,
}

/// The message a removed `--data` mode is refused with.
pub const REMOVED_DATA_MODE_MESSAGE: &str = "was removed: sandboxes no longer copy real tenant data (no preprod dump, no Xata branch). Use `--data seed --scenario <pack>` instead; `--scenario` defaults to `e2e-minimal`";

/// Parse `--data`, refusing the removed modes with their replacement.
pub fn parse_hosted_data_mode(value: &str) -> Result<HostedDataMode, String> {
    match value {
        "seed" => Ok(HostedDataMode::Seed),
        "clone" | "branch" => Err(format!("`--data {value}` {REMOVED_DATA_MODE_MESSAGE}")),
        other => Err(format!(
            "`{other}` is not a data mode; the only mode is `seed` (`--data seed --scenario <pack>`)"
        )),
    }
}

impl HostedDataMode {
    /// The token the supervisor contract carries. Stable: it is written into
    /// the sandbox's environment, not only printed.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seed => "seed",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ShareMode {
    Tailscale,
}

#[derive(Clone, Debug, Args)]
pub struct StackUrlArgs {
    /// Binding to resolve. Omit to print every sandbox URL.
    pub binding: Option<String>,

    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Lifetime of each signed Daytona preview URL, in seconds (60..=86400).
    #[arg(long = "expires", value_name = "SECS", default_value_t = repobox_runtime_daytona::DEFAULT_EXPIRES_SECONDS)]
    pub expires: u64,

    /// Also print the header that suppresses the browser preview warning.
    #[arg(long = "header")]
    pub header: bool,

    /// Print only the noVNC desktop URL, starting the desktop if it is not up.
    #[arg(long = "desktop")]
    pub desktop: bool,
}

#[derive(Clone, Debug, Args)]
pub struct StackExecArgs {
    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Command argv. Place after `--`.
    #[arg(last = true)]
    pub command: Vec<String>,
}

#[derive(Clone, Debug, Args)]
pub struct StackListArgs {
    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Include Xata sandbox branches and their verified Repobox identity status.
    #[arg(long)]
    pub remote: bool,
}

#[derive(Clone, Debug, Args)]
pub struct StackPruneArgs {
    /// Only reap identity-stamped Xata sandboxes strictly older than this duration (for example `168h`).
    ///
    /// A hosted Modal record is governed by its own `expires_at` instead — the
    /// timeout its sandbox was created with — so this duration never shortens a
    /// live sandbox's TTL. It is the floor only for hosted records that carry
    /// no readable expiry.
    #[arg(long, value_name = "DURATION")]
    pub older_than: Option<String>,
}

#[derive(Clone, Debug, Args)]
pub struct StackLogsArgs {
    /// Binding name. Omit for every sandbox member, or for the supervisor log
    /// of a hosted Modal sandbox.
    pub binding: Option<String>,

    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Continue streaming new log lines.
    #[arg(long, short = 'f')]
    pub follow: bool,

    /// Number of historical lines per member.
    #[arg(long, default_value_t = 200)]
    pub tail: usize,
}

#[derive(Clone, Debug, Args)]
pub struct StackSyncArgs {
    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Hosted runtime this sync expects. Optional, and validated against the
    /// launch record's own provider rather than used to choose one: a read or
    /// write verb dispatches on the record, so naming the wrong runtime is a
    /// refusal and never a second sandbox.
    #[arg(long, value_name = "RUNTIME", value_parser = runtime_selector_parser())]
    pub runtime: Option<RuntimeSelector>,

    /// Restart the services whose repository this sync changed, so the edit is
    /// live rather than merely on disk.
    #[arg(long)]
    pub restart: bool,
}

#[derive(Clone, Debug, Args)]
pub struct StackRestartArgs {
    /// Service to restart. On a Daytona sandbox: frontend, api, worker or all
    /// (the default). On a local stack: the binding name, which is required.
    ///
    /// Deliberately a free-form string rather than a `ValueEnum`: the two
    /// runtimes have different vocabularies — a local stack restarts whatever
    /// binding the manifest declares — and a value set that covered both would
    /// advertise `frontend` to a local stack that has no such binding. The
    /// Daytona path validates against its own four tokens and refuses an
    /// unknown one by name.
    pub binding: Option<String>,

    #[command(flatten)]
    pub environment: EnvironmentSelector,

    /// Hosted runtime this restart expects. Optional, and validated against the
    /// launch record's own provider rather than used to choose one.
    #[arg(long, value_name = "RUNTIME", value_parser = runtime_selector_parser())]
    pub runtime: Option<RuntimeSelector>,
}

#[derive(Clone, Debug, Subcommand)]
pub enum AuthCommand {
    /// Authenticate through a browser or service-token environment variables.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox auth login\n  repobox auth login --no-browser\n  repobox auth login --json --no-input\n  export PLANETSCALE_SERVICE_TOKEN_ID=id\n  export PLANETSCALE_SERVICE_TOKEN=secret\n  repobox auth login --no-input --json"
    )]
    Login(AuthLoginArgs),
    /// Show where credentials resolve from and validate them.
    #[command(after_long_help = "EXAMPLES:\n  repobox auth status\n  repobox auth status --json")]
    Status,
    /// Revoke browser auth and remove locally stored credentials.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox auth logout\n  repobox auth logout --yes --no-input --json"
    )]
    Logout,
}

#[derive(Clone, Debug, Args)]
pub struct AuthLoginArgs {
    /// Use service-token auth with this ID instead of browser auth.
    #[arg(long, env = "PLANETSCALE_SERVICE_TOKEN_ID")]
    pub token_id: Option<String>,

    /// Print the device-approval URL without opening a browser.
    #[arg(long)]
    pub no_browser: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum EnvCommand {
    /// List known environments.
    #[command(after_long_help = "EXAMPLES:\n  repobox env list\n  repobox env list --json")]
    List,
    /// Provision an environment without starting services.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox env create feature/demo --yes\n  repobox env create main --create-backup --wait --dry-run --json"
    )]
    Create(EnvCreateArgs),
    /// Delete an environment's remote database branches.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox env delete feature/demo --dry-run --json\n  repobox env delete feature/demo --yes"
    )]
    Delete(EnvDeleteArgs),
    /// Delete Repobox environments whose Git branches are merged.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox env prune --dry-run --json\n  repobox env prune --fetch --yes"
    )]
    Prune(EnvPruneArgs),
}

#[derive(Clone, Debug, Args)]
pub struct EnvCreateArgs {
    /// Environment name. Defaults to the current Git branch.
    pub name: Option<String>,

    /// Create an immediate base backup if necessary.
    #[arg(long)]
    pub create_backup: bool,

    /// Wait for an in-progress base backup instead of failing fast.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Clone, Debug, Args)]
pub struct EnvDeleteArgs {
    pub name: String,

    /// Keep local metadata after removing provider resources.
    #[arg(long)]
    pub keep_state: bool,
}

#[derive(Clone, Debug, Args)]
pub struct EnvPruneArgs {
    /// Fetch and prune remote Git refs before finding merged branches.
    #[arg(long)]
    pub fetch: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum ServiceCommand {
    /// List local and remote service bindings.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox service list\n  repobox service list --environment feature/demo --json"
    )]
    List(EnvironmentSelector),
    /// Show one service's state.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox service status web\n  repobox service status web --json"
    )]
    Status(ServiceTarget),
    /// Restart a local service.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox service restart web\n  repobox service restart worker --json"
    )]
    Restart(ServiceTarget),
    /// Stream one service's logs.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox service logs web --follow\n  repobox service logs worker --tail 50 --json"
    )]
    Logs(ServiceLogsArgs),
}

#[derive(Clone, Debug, Args)]
pub struct ServiceTarget {
    pub service: String,

    #[command(flatten)]
    pub environment: EnvironmentSelector,
}

#[derive(Clone, Debug, Args)]
pub struct ServiceLogsArgs {
    pub service: String,

    #[arg(long, short = 'f')]
    pub follow: bool,

    #[arg(long, default_value_t = 200)]
    pub tail: usize,
}

#[derive(Clone, Debug, Subcommand)]
pub enum JobCommand {
    /// List durable jobs for this project.
    #[command(after_long_help = "EXAMPLES:\n  repobox job list\n  repobox job list --json")]
    List,
    /// Show a job by UUID or `latest`.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox job view latest --json\n  repobox job view 018f6f4e-7040-7000-8000-000000000001 --exit-status"
    )]
    View(JobViewArgs),
    /// Resume an interrupted or degraded job.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox job resume 018f6f4e-7040-7000-8000-000000000001 --wait\n  repobox job resume 018f6f4e-7040-7000-8000-000000000001 --create-backup --dry-run --json"
    )]
    Resume(JobResumeArgs),
    /// Mark a non-terminal job canceled.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox job cancel 018f6f4e-7040-7000-8000-000000000001\n  repobox job cancel 018f6f4e-7040-7000-8000-000000000001 --yes --json"
    )]
    Cancel(JobTarget),
}

#[derive(Clone, Debug, Args)]
pub struct JobViewArgs {
    pub id: String,

    /// Exit non-zero unless the job succeeded.
    #[arg(long)]
    pub exit_status: bool,
}

#[derive(Clone, Debug, Args)]
pub struct JobTarget {
    pub id: String,
}

#[derive(Clone, Debug, Args)]
pub struct JobResumeArgs {
    pub id: String,

    /// Create an immediate base backup if the resumed operation needs one.
    #[arg(long)]
    pub create_backup: bool,

    /// Wait for an in-progress base backup instead of failing fast.
    #[arg(long)]
    pub wait: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum ConfigCommand {
    /// Detect runtime and database services without writing files.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox config detect\n  repobox config detect --json"
    )]
    Detect,
    /// Print the resolved repository configuration.
    #[command(after_long_help = "EXAMPLES:\n  repobox config view\n  repobox config view --json")]
    View,
    /// Print the versioned JSON Schema.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox config schema --json\n  repobox config schema --workspace --json\n  repobox config schema --json | jq '.data'"
    )]
    Schema(ConfigSchemaArgs),
    /// Validate a project or workspace config file (defaults to discovered `repobox.workspace.yml` or `.repobox.yml`).
    #[command(
        after_long_help = "EXAMPLES:\n  repobox config validate\n  repobox config validate ./fixtures/repobox.yml --json\n  repobox config validate repobox.workspace.yml"
    )]
    Validate(ConfigValidateArgs),
    /// Apply an RFC 7396 JSON Merge Patch atomically.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox config update --patch '{\"agents\":{\"claude\":true}}' --dry-run --json\n  repobox config update --patch '{\"data\":{\"allow_copy\":true}}'"
    )]
    Update(ConfigUpdateArgs),
}

#[derive(Clone, Debug, Args)]
pub struct ConfigSchemaArgs {
    /// Print the workspace manifest schema instead of the repository config schema.
    #[arg(long)]
    pub workspace: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ConfigValidateArgs {
    pub path: Option<PathBuf>,
}

#[derive(Clone, Debug, Args)]
pub struct ConfigUpdateArgs {
    /// JSON Merge Patch object.
    #[arg(long, value_name = "JSON")]
    pub patch: Option<String>,
}

#[derive(Clone, Copy, Debug, Subcommand)]
pub enum TelemetryCommand {
    #[command(
        after_long_help = "EXAMPLES:\n  repobox telemetry status\n  repobox telemetry status --json"
    )]
    Status,
    #[command(
        after_long_help = "EXAMPLES:\n  repobox telemetry enable\n  repobox telemetry enable --json"
    )]
    Enable,
    #[command(
        after_long_help = "EXAMPLES:\n  repobox telemetry disable\n  repobox telemetry disable --json"
    )]
    Disable,
}

#[derive(Clone, Debug, Args)]
pub struct UpdateArgs {
    /// Only report whether an update exists.
    #[arg(long)]
    pub check: bool,
}

#[derive(Clone, Debug, Args)]
pub struct DoctorArgs {
    /// Include provider network checks.
    #[arg(long)]
    pub online: bool,
}

#[derive(Clone, Debug, Args)]
pub struct CompletionArgs {
    pub shell: CompletionShell,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Elvish,
    Fish,
    PowerShell,
    Zsh,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgentContextArgs {
    /// Include the versioned config and output schemas.
    #[arg(long)]
    pub schemas: bool,
}

#[derive(Clone, Debug, Args)]
pub struct HelpArgs {
    /// setup, agents, data, connections, environment, environments, formatting, config, exit-codes, or stack.
    pub topic: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn stack_command(args: &[&str]) -> StackCommand {
        match Cli::try_parse_from(args)
            .expect("stack invocation should parse")
            .command
        {
            Some(Command::Stack(command)) => command,
            other => panic!("expected a stack command, got {other:?}"),
        }
    }

    fn up_args(args: &[&str]) -> StackUpArgs {
        match stack_command(args) {
            StackCommand::Up(args) => args,
            other => panic!("expected `stack up`, got {other:?}"),
        }
    }

    fn stack_up_arg(id: &str) -> clap::Arg {
        Cli::command()
            .get_subcommands()
            .find(|command| command.get_name() == "stack")
            .expect("stack subcommand exists")
            .get_subcommands()
            .find(|command| command.get_name() == "up")
            .expect("stack up subcommand exists")
            .get_arguments()
            .find(|arg| arg.get_id() == id)
            .unwrap_or_else(|| panic!("stack up should declare a `{id}` argument"))
            .clone()
    }

    #[test]
    fn stack_up_repeatable_mode_flags_accumulate() {
        let args = up_args(&[
            "repobox", "stack", "up", "--local", "web", "--local", "api", "--branch", "postgres",
            "--shared", "redis", "--hosted", "search", "--off", "mailer", "--image", "worker",
        ]);
        assert_eq!(args.local, ["web", "api"]);
        assert_eq!(args.branch, ["postgres"]);
        assert_eq!(args.shared, ["redis"]);
        assert_eq!(args.hosted, ["search"]);
        assert_eq!(args.off, ["mailer"]);
        assert_eq!(args.image, ["worker"]);
        let hosted = stack_up_arg("hosted");
        let names = hosted
            .get_value_names()
            .expect("hosted value_name")
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(names, ["BINDING|modal"]);
        assert!(matches!(hosted.get_action(), ArgAction::Append));
    }

    #[test]
    fn stack_up_hosted_modal_token_is_still_accumulated_by_clap() {
        let args = up_args(&[
            "repobox", "stack", "up", "--hosted", "modal", "--hosted", "search",
        ]);
        assert_eq!(args.hosted, ["modal", "search"]);
    }

    /// The canonical selector parses, is not repeatable, and clap lists every
    /// valid value for a typo rather than letting one reach the launch path.
    #[test]
    fn stack_up_runtime_parses_every_token_and_refuses_the_rest() {
        for token in RuntimeSelector::TOKENS {
            let args = up_args(&["repobox", "stack", "up", "--runtime", token]);
            assert_eq!(args.runtime, RuntimeSelector::from_token(token));
        }
        assert_eq!(up_args(&["repobox", "stack", "up"]).runtime, None);

        let rejected = Cli::try_parse_from(["repobox", "stack", "up", "--runtime", "bogus"])
            .expect_err("an unknown runtime is a clap error");
        let rendered = rejected.to_string();
        for token in RuntimeSelector::TOKENS {
            assert!(
                rendered.contains(token),
                "the clap error must list `{token}`: {rendered}"
            );
        }

        Cli::try_parse_from([
            "repobox",
            "stack",
            "up",
            "--runtime",
            "modal",
            "--runtime",
            "local",
        ])
        .expect_err("one stack runs on exactly one runtime, so --runtime is not repeatable");
    }

    #[test]
    fn stack_up_local_and_branch_split_on_commas() {
        let args = up_args(&[
            "repobox",
            "stack",
            "up",
            "--local",
            "web,api",
            "--branch",
            "postgres,redis",
        ]);
        assert_eq!(args.local, ["web", "api"]);
        assert_eq!(args.branch, ["postgres", "redis"]);
    }

    #[test]
    fn stack_up_mode_flags_are_not_clap_env_backed() {
        let local = stack_up_arg("local");
        assert_eq!(local.get_env(), None);
        assert_eq!(local.get_value_delimiter(), Some(','));
        assert!(matches!(local.get_action(), ArgAction::Append));

        let branch = stack_up_arg("branch");
        assert_eq!(branch.get_env(), None);
        assert_eq!(branch.get_value_delimiter(), Some(','));
        assert!(matches!(branch.get_action(), ArgAction::Append));

        let image = stack_up_arg("image");
        assert_eq!(image.get_env(), None);
        assert!(matches!(image.get_action(), ArgAction::Append));
    }

    #[test]
    fn stack_exec_captures_trailing_argv_verbatim() {
        // Everything after `--` is captured, including tokens that look like flags.
        match stack_command(&[
            "repobox", "stack", "exec", "--", "uv", "run", "pytest", "-k", "smoke",
        ]) {
            StackCommand::Exec(args) => {
                assert_eq!(args.command, ["uv", "run", "pytest", "-k", "smoke"]);
            }
            other => panic!("expected `stack exec`, got {other:?}"),
        }
    }

    #[test]
    fn stack_exec_environment_selector_precedes_trailing_argv() {
        match stack_command(&[
            "repobox",
            "stack",
            "exec",
            "--environment",
            "feature/demo",
            "--",
            "alembic",
            "current",
        ]) {
            StackCommand::Exec(args) => {
                assert_eq!(
                    args.environment.environment.as_deref(),
                    Some("feature/demo")
                );
                assert_eq!(args.command, ["alembic", "current"]);
            }
            other => panic!("expected `stack exec`, got {other:?}"),
        }
    }

    #[test]
    fn stack_url_binding_positional_is_optional() {
        match stack_command(&["repobox", "stack", "url"]) {
            StackCommand::Url(args) => assert_eq!(args.binding, None),
            other => panic!("expected `stack url`, got {other:?}"),
        }
        match stack_command(&["repobox", "stack", "url", "web"]) {
            StackCommand::Url(args) => assert_eq!(args.binding.as_deref(), Some("web")),
            other => panic!("expected `stack url`, got {other:?}"),
        }
    }

    #[test]
    fn stack_url_accepts_an_environment_selector_with_or_without_a_binding() {
        match stack_command(&["repobox", "stack", "url", "--environment", "feature/demo"]) {
            StackCommand::Url(args) => {
                assert_eq!(args.binding, None);
                assert_eq!(
                    args.environment.environment.as_deref(),
                    Some("feature/demo")
                );
            }
            other => panic!("expected `stack url`, got {other:?}"),
        }
        match stack_command(&[
            "repobox",
            "stack",
            "url",
            "web",
            "--environment",
            "feature/demo",
        ]) {
            StackCommand::Url(args) => {
                assert_eq!(args.binding.as_deref(), Some("web"));
                assert_eq!(
                    args.environment.environment.as_deref(),
                    Some("feature/demo")
                );
            }
            other => panic!("expected `stack url`, got {other:?}"),
        }
        // The flag may also precede the positional, which is how the
        // golden-dogfood gate writes it.
        match stack_command(&[
            "repobox",
            "stack",
            "url",
            "--environment",
            "feature/demo",
            "web",
        ]) {
            StackCommand::Url(args) => {
                assert_eq!(args.binding.as_deref(), Some("web"));
                assert_eq!(
                    args.environment.environment.as_deref(),
                    Some("feature/demo")
                );
            }
            other => panic!("expected `stack url`, got {other:?}"),
        }
    }

    #[test]
    fn stack_list_accepts_remote_flag() {
        match stack_command(&["repobox", "stack", "list", "--remote"]) {
            StackCommand::List(args) => assert!(args.remote),
            other => panic!("expected `stack list`, got {other:?}"),
        }
    }

    #[test]
    fn stack_up_rejects_unknown_flags_with_exit_code_two() {
        let error = Cli::try_parse_from(["repobox", "stack", "up", "--nonsense"])
            .expect_err("an unknown flag must be rejected");
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn stack_up_global_flags_do_not_consume_positionals() {
        // --json is a global on Cli, not a stack-up value; parsing must still succeed.
        let args = up_args(&[
            "repobox",
            "stack",
            "up",
            "--local",
            "web",
            "--json",
            "--no-input",
        ]);
        assert_eq!(args.local, ["web"]);
    }

    fn init_args(args: &[&str]) -> InitArgs {
        match Cli::try_parse_from(args)
            .expect("init invocation should parse")
            .command
        {
            Some(Command::Init(args)) => args,
            other => panic!("expected `init`, got {other:?}"),
        }
    }

    #[test]
    fn init_workspace_flag_parses_without_organization_or_runtime() {
        let args = init_args(&["repobox", "init", "--workspace"]);
        assert!(args.workspace);
        assert!(args.organization.is_none());
        assert!(args.database.is_empty());
        assert!(args.command.is_empty());
    }

    #[test]
    fn init_workspace_conflicts_with_runtime_database_and_native_command() {
        for args in [
            &["repobox", "init", "--workspace", "--runtime", "native"][..],
            &["repobox", "init", "--workspace", "--database", "db=app"][..],
            &["repobox", "init", "--workspace", "--", "node", "server.js"][..],
        ] {
            let error = Cli::try_parse_from(args).expect_err("workspace init rejects v0.1 flags");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
            assert_eq!(error.exit_code(), 2);
        }
    }
}
