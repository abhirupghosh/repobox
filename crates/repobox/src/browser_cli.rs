use crate::cli::EnvironmentSelector;
use clap::{Args, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Preset {
    /// Responsive 390 x 844 CSS pixels, rendered at 3x density.
    Phone,
    /// Responsive 1440 x 900 CSS pixels, rendered at 2x density.
    Laptop,
}
impl Preset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::Laptop => "laptop",
        }
    }
}

#[derive(Clone, Debug, Subcommand)]
pub enum BrowserCommand {
    /// Install the pinned browser and recording tools in an existing Daytona stack.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox browser setup -e demo --json\n  repobox browser setup -e demo --dry-run --json\n\nAlready installed tools are reused. No sandbox or data environment is created."
    )]
    Setup(EnvironmentSelector),
    /// Print the bundled Claude/Codex workflow skill (no workspace required).
    #[command(
        after_long_help = "EXAMPLES:\n  repobox browser skill\n  repobox browser skill --json"
    )]
    Skill,
    /// Open an owned browser in an already running Daytona stack.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox browser open --preset phone -e demo --json\n  repobox browser open --preset laptop --dry-run --json\n\nThe browser opens about:blank. Navigate inside the sandbox with browser exec.\nPhone means responsive Chromium emulation, not a physical iPhone."
    )]
    Open(BrowserOpen),
    /// List browser sessions recorded on this host for this workspace.
    #[command(after_long_help = "EXAMPLES:\n  repobox browser list --json")]
    List,
    /// Check the live browser and recorder. Only this read accepts latest.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox browser status latest --json\n  repobox browser status bs_UUID --json"
    )]
    Status(SessionId),
    /// Execute one Playwright action while the session and recorder stay alive.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox browser exec bs_UUID -- goto http://localhost:3517\n  repobox browser exec bs_UUID -- snapshot\n  repobox browser exec bs_UUID --recording ev_UUID -- click 'role=button[name=Save]'\n  repobox browser exec bs_UUID --stdin -- fill 'label=Password'\n\nACTIONS:\n  goto URL; snapshot; click|dblclick|hover|check|uncheck SELECTOR;\n  fill|type SELECTOR VALUE; press SELECTOR KEY; select SELECTOR VALUE;\n  scroll X Y [SELECTOR]; wait SELECTOR; get title|url|text [SELECTOR].\nUse CSS or role=button[name=Save], label=Email, text=Continue,\nplaceholder=Search, testid=submit. Pipe credentials through --stdin with fill/type.\nAfter an interrupted action, observe before retrying."
    )]
    Exec(BrowserExec),
    /// Close the exact session after its evidence has been stopped.
    #[command(after_long_help = "EXAMPLES:\n  repobox browser close bs_UUID --json")]
    Close(SessionId),
}
#[derive(Clone, Debug, Args)]
pub struct BrowserOpen {
    #[command(flatten)]
    pub environment: EnvironmentSelector,
    /// Fixed responsive layout and capture density.
    #[arg(long, value_enum, default_value = "laptop")]
    pub preset: Preset,
}
#[derive(Clone, Debug, Args)]
pub struct SessionId {
    /// Exact `bs_UUID`; status alone also accepts latest.
    pub session: String,
}
#[derive(Clone, Debug, Args)]
pub struct BrowserExec {
    /// Exact `bs_UUID` returned by browser open.
    pub session: String,
    /// Read the fill/type value from piped stdin (64 KiB maximum).
    #[arg(long)]
    pub stdin: bool,
    /// Refuse the action unless this exact evidence run is actively recording.
    #[arg(long, value_name = "RUN")]
    pub recording: Option<String>,
    /// Browser action and arguments, following --.
    #[arg(last = true, required = true, num_args = 1..)]
    pub args: Vec<String>,
}
#[derive(Clone, Debug, Subcommand)]
pub enum EvidenceCommand {
    /// Begin a bounded continuous MP4 recording with a visible cursor.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox evidence start --session bs_UUID --label 'Save flow' --json\n  repobox evidence start --session bs_UUID --max-seconds 120 --json\n\nRecording starts before this command succeeds. A duration limit seals the run;\ninspect status before further clicks if the recording may have expired."
    )]
    Start(EvidenceStart),
    /// Capture a sharp viewport PNG in the same run and browser.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox evidence screenshot ev_UUID --label 'Saved state' --json"
    )]
    Screenshot(EvidenceScreenshot),
    /// Show an optional caption in the actual recording surface.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox evidence annotate ev_UUID --text 'Save the new contact' --duration-ms 3000 --json"
    )]
    Annotate(EvidenceAnnotate),
    /// Seal and download a run with checksum verification; safe to retry.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox evidence stop ev_UUID --json\n\nThe browser remains open. A retry downloads any artifacts not yet verified.\nAn interrupted capture is reported as incomplete, never as a clean run."
    )]
    Stop(RunId),
    /// List evidence runs recorded on this host for this workspace.
    #[command(after_long_help = "EXAMPLES:\n  repobox evidence list --json")]
    List,
    /// Inspect local metadata, artifact paths, and completion status.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox evidence view latest --json\n  repobox evidence view ev_UUID --exit-status --json"
    )]
    View(EvidenceView),
    /// Upload verified artifacts and create one evidence comment on an explicit PR.
    #[command(
        after_long_help = "EXAMPLES:\n  repobox evidence publish ev_UUID --pr https://github.com/acme/app/pull/42 --json\n  repobox evidence publish ev_UUID --pr https://github.com/acme/app/pull/42 --body-file notes.md --dry-run --json\n\nUses this host's gh login (gh 2.99+). Repeating the same run and PR reconciles\nits existing comment. A partial or uncertain upload never creates a second comment."
    )]
    Publish(EvidencePublish),
}
#[derive(Clone, Debug, Args)]
pub struct EvidenceStart {
    /// Exact `bs_UUID` to record.
    #[arg(long)]
    pub session: String,
    /// Human-readable purpose of this run.
    #[arg(long)]
    pub label: Option<String>,
    /// Duration limit in seconds; reaching it seals the run without resuming.
    #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u16).range(1..=600))]
    pub max_seconds: u16,
}
#[derive(Clone, Debug, Args)]
pub struct RunId {
    /// Exact `ev_UUID` returned by evidence start.
    pub run: String,
}
#[derive(Clone, Debug, Args)]
pub struct EvidenceScreenshot {
    pub run: String,
    /// Caption to retain with this screenshot.
    #[arg(long)]
    pub label: Option<String>,
}
#[derive(Clone, Debug, Args)]
pub struct EvidenceAnnotate {
    pub run: String,
    #[arg(long)]
    pub text: String,
    #[arg(long, default_value_t = 3000, value_parser = clap::value_parser!(u32).range(100..=30000))]
    pub duration_ms: u32,
}
#[derive(Clone, Debug, Args)]
pub struct EvidenceView {
    /// Exact `ev_UUID` or latest (read only).
    pub run: String,
    /// Exit nonzero unless the run is complete and downloaded.
    #[arg(long)]
    pub exit_status: bool,
}
#[derive(Clone, Debug, Args)]
pub struct EvidencePublish {
    pub run: String,
    /// Full PR URL; never inferred from the checkout.
    #[arg(long)]
    pub pr: String,
    /// Optional Markdown narrative.
    #[arg(long)]
    pub body_file: Option<PathBuf>,
}
