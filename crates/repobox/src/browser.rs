//! Host coordination for owned Daytona browser sessions and durable evidence.
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use repobox_core::{ErrorKind, RepoboxError, Result};
use repobox_runtime_daytona::browser as runtime;
use repobox_runtime_hosted::record::HostedRecord;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::browser_cli::{BrowserCommand, EvidenceCommand};
use crate::cli::Cli;
use crate::output::Output;
use crate::stack::{WorkspaceContext, daytona_runtime, hosted_record_for, selected_environment};

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub(crate) struct BrowserSession {
    pub schema_version: u32,
    pub id: String,
    pub environment: String,
    pub sandbox_id: String,
    pub preset: String,
    pub status: String,
    pub created_at: String,
    pub boot_command_id: Option<String>,
    pub workspace_id: String,
    pub remote: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub(crate) struct EvidenceRun {
    pub schema_version: u32,
    pub id: String,
    pub session_id: String,
    pub environment: String,
    pub sandbox_id: String,
    pub created_at: String,
    pub label: Option<String>,
    pub provenance: Value,
    pub manifest: Value,
    pub downloaded: bool,
    pub directory: PathBuf,
    pub local_artifacts: BTreeMap<String, PathBuf>,
}

struct Store {
    root: PathBuf,
}
impl Store {
    fn new(context: &WorkspaceContext) -> Self {
        Self {
            root: context
                .paths
                .state_dir
                .join("workspaces")
                .join(context.config.workspace.id.to_string())
                .join("browser-evidence"),
        }
    }
    fn session_path(&self, id: &str) -> Result<PathBuf> {
        exact_id(id, "bs_")?;
        Ok(self.root.join("sessions").join(id).join("session.json"))
    }
    fn run_path(&self, id: &str) -> Result<PathBuf> {
        exact_id(id, "ev_")?;
        Ok(self.root.join("runs").join(id).join("run.json"))
    }
    fn session(&self, id: &str, latest: bool) -> Result<BrowserSession> {
        let id = self.resolve(id, "sessions", "session.json", latest)?;
        let record: BrowserSession = read_json(&self.session_path(&id)?)?;
        if record.id != id {
            return Err(state_error("browser session identity mismatch"));
        }
        Ok(record)
    }
    fn run(&self, id: &str, latest: bool) -> Result<EvidenceRun> {
        let id = self.resolve(id, "runs", "run.json", latest)?;
        let record: EvidenceRun = read_json(&self.run_path(&id)?)?;
        if record.id != id || record.directory != self.run_path(&id)?.parent().unwrap() {
            return Err(state_error("evidence run identity or directory mismatch"));
        }
        Ok(record)
    }
    fn resolve(&self, id: &str, group: &str, file: &str, latest: bool) -> Result<String> {
        if id != "latest" {
            return Ok(id.to_owned());
        }
        if !latest {
            return Err(usage(
                "browser_exact_id_required",
                "Mutations require an exact ID; latest is read-only.",
            ));
        }
        self.list(group, file)?
            .last()
            .and_then(|row| row["id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                RepoboxError::new(
                    ErrorKind::NotFound,
                    "browser_state_not_found",
                    "No recorded sessions or runs exist in this workspace.",
                )
            })
    }
    fn list(&self, group: &str, file: &str) -> Result<Vec<Value>> {
        let directory = self.root.join(group);
        if !directory.exists() {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && entry.path().join(file).is_file() {
                rows.push(read_json::<Value>(&entry.path().join(file))?);
            }
        }
        rows.sort_by(|a, b| a["created_at"].as_str().cmp(&b["created_at"].as_str()));
        Ok(rows)
    }
    fn save_session(&self, session: &BrowserSession) -> Result<()> {
        write_json(&self.session_path(&session.id)?, session)
    }
    fn save_run(&self, run: &EvidenceRun) -> Result<()> {
        write_json(&self.run_path(&run.id)?, run)
    }
}

pub(crate) async fn browser_command(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    command: BrowserCommand,
) -> Result<()> {
    if matches!(command, BrowserCommand::Skill) {
        let skill = include_str!("../skills/repobox-browser/SKILL.md");
        return output.human_or_data(
            "browser skill",
            &json!({"name":"repobox-browser","content":skill}),
            skill,
        );
    }
    let context = WorkspaceContext::load(repository)?;
    let store = Store::new(&context);
    match command {
        BrowserCommand::Skill => unreachable!("handled before workspace discovery"),
        BrowserCommand::Setup(selector) => {
            let environment =
                selected_environment(repository, selector.environment.as_deref(), cli.dry_run)
                    .await?;
            let record = daytona_record(&context, &environment)?;
            if cli.dry_run {
                return dry_run(
                    output,
                    "browser setup",
                    &environment,
                    json!({"sandbox_id":record.sandbox_id,"playwright":"1.60.0"}),
                );
            }
            ensure_running(&context, &environment, &record).await?;
            output.stream(
                "browser_installing",
                &json!({"environment":environment,"sandbox_id":record.sandbox_id}),
            )?;
            let installed = runtime::setup(record.sandbox_id.as_deref().unwrap()).await?;
            output.stream_mutation(
                &installed,
                None,
                Some(
                    "Pinned browser tools remain available for later sessions in this sandbox."
                        .to_owned(),
                ),
            )
        }
        BrowserCommand::List => {
            output.data("browser list", &store.list("sessions", "session.json")?)
        }
        BrowserCommand::Open(args) => {
            let environment = selected_environment(
                repository,
                args.environment.environment.as_deref(),
                cli.dry_run,
            )
            .await?;
            let record = daytona_record(&context, &environment)?;
            if cli.dry_run {
                return dry_run(
                    output,
                    "browser open",
                    &environment,
                    json!({"preset":args.preset.as_str(),"sandbox_id":record.sandbox_id}),
                );
            }
            ensure_running(&context, &environment, &record).await?;
            let mut session = BrowserSession {
                schema_version: 1,
                id: format!("bs_{}", Uuid::now_v7()),
                environment,
                sandbox_id: record.sandbox_id.clone().unwrap(),
                preset: args.preset.as_str().to_owned(),
                status: "starting".to_owned(),
                created_at: Utc::now().to_rfc3339(),
                boot_command_id: record.boot_command_id,
                workspace_id: context.config.workspace.id.to_string(),
                remote: Value::Null,
            };
            store.save_session(&session)?;
            output.stream("browser_starting", &session)?;
            session.remote = runtime::open(&session.sandbox_id, &session.id, &session.preset).await.map_err(|e| e.with_suggestion(format!("Inspect `repobox browser status {} --json`; close that exact ID before opening another session.",session.id)))?;
            "open".clone_into(&mut session.status);
            store.save_session(&session)?;
            output.stream_mutation(
                &session,
                Some(format!("repobox browser close {}", session.id)),
                None,
            )
        }
        BrowserCommand::Status(args) => {
            let session = store.session(&args.session, true)?;
            if session.status == "closed" {
                return output.data("browser status", &session);
            }
            validate_live_session(&context, &session).await?;
            let live = request(&session, json!({"method":"status"})).await?;
            output.data("browser status", &json!({"session":session,"live":live}))
        }
        BrowserCommand::Exec(args) => {
            let session = store.session(&args.session, false)?;
            validate_action_args(&args.args, args.stdin)?;
            if let Some(id) = &args.recording {
                let run = store.run(id, false)?;
                if run.session_id != session.id {
                    return Err(usage(
                        "browser_recording_mismatch",
                        "The requested recording belongs to a different browser session.",
                    ));
                }
            }
            if cli.dry_run {
                return dry_run(
                    output,
                    "browser exec",
                    &session.environment,
                    json!({"session_id":session.id,"action":args.args[0],"stdin":args.stdin}),
                );
            }
            let input = if args.stdin {
                Some(read_action_stdin().await?)
            } else {
                None
            };
            let _lock = lock_path(&store.session_path(&session.id)?.with_extension("lock"))?;
            validate_live_session(&context, &session).await?;
            let mut value = json!({"method":"action","args":args.args});
            if let Some(id) = args.recording {
                value["recording_run_id"] = json!(id);
            }
            if let Some(input) = input {
                value["stdin"] = Value::String(input);
            }
            let result = request(&session, value).await.map_err(|e| e.with_suggestion(format!("An action may have taken effect. Observe with `repobox browser exec {} -- snapshot` before retrying; inspect `repobox browser status {} --json` for recording state.",session.id,session.id)))?;
            mutation(
                output,
                "browser exec",
                &result,
                "Browser actions may change application state; no automatic inverse exists.",
            )
        }
        BrowserCommand::Close(args) => {
            let mut session = store.session(&args.session, false)?;
            if cli.dry_run {
                return dry_run(
                    output,
                    "browser close",
                    &session.environment,
                    json!({"session_id":session.id}),
                );
            }
            let _lock = lock_path(&store.session_path(&session.id)?.with_extension("lock"))?;
            if session.status != "closed" {
                for run in store.list("runs", "run.json")? {
                    if run["session_id"] == session.id
                        && matches!(
                            run["manifest"]["status"].as_str(),
                            Some("recording" | "starting")
                        )
                    {
                        return Err(RepoboxError::new(ErrorKind::Conflict,"browser_recording_active","Stop and download the active evidence run before closing this browser.").with_suggestion(format!("Run `repobox evidence stop {} --json`.", run["id"].as_str().unwrap_or("ev_UUID"))));
                    }
                }
                runtime::close(&session.sandbox_id, &session.id).await?;
                "closed".clone_into(&mut session.status);
                store.save_session(&session)?;
            }
            mutation(
                output,
                "browser close",
                &session,
                "Closing a session ends its browser process; open a new session to continue.",
            )
        }
    }
}

pub(crate) async fn evidence_command(
    cli: &Cli,
    output: &Output,
    repository: &Path,
    mut command: EvidenceCommand,
) -> Result<()> {
    if let EvidenceCommand::Publish(args) = &mut command {
        args.pr = crate::evidence_publish::validate_pr_url(&args.pr)?;
    }
    let context = WorkspaceContext::load(repository)?;
    let store = Store::new(&context);
    match command {
        EvidenceCommand::List => output.data("evidence list", &store.list("runs", "run.json")?),
        EvidenceCommand::View(args) => {
            let run = store.run(&args.run, true)?;
            output.data("evidence view", &run)?;
            if args.exit_status && (!run.downloaded || run.manifest["status"] != "complete") {
                return Err(incomplete(&run.id));
            }
            Ok(())
        }
        EvidenceCommand::Start(args) => {
            let session = store.session(&args.session, false)?;
            bounded_text(args.label.as_deref(), 500)?;
            if cli.dry_run {
                return dry_run(
                    output,
                    "evidence start",
                    &session.environment,
                    json!({"session_id":session.id,"max_seconds":args.max_seconds}),
                );
            }
            let _lock = lock_path(&store.session_path(&session.id)?.with_extension("lock"))?;
            let record = validate_live_session(&context, &session).await?;
            let live = request(&session, json!({"method":"status"})).await?;
            if live.get("active_run_id").is_some_and(|id| !id.is_null()) {
                return Err(RepoboxError::new(
                    ErrorKind::Conflict,
                    "browser_recording_active",
                    "This browser already has an active recording.",
                )
                .with_suggestion("Stop the exact active run before starting another recording."));
            }
            let id = format!("ev_{}", Uuid::now_v7());
            let mut run = EvidenceRun {
                schema_version: 1,
                id: id.clone(),
                session_id: session.id.clone(),
                environment: session.environment.clone(),
                sandbox_id: session.sandbox_id.clone(),
                created_at: Utc::now().to_rfc3339(),
                label: args.label,
                provenance: json!({"source":"hosted_launch_record","synced_commits":record.synced_commits,"boot_command_id":record.boot_command_id}),
                manifest: json!({"id":id,"session_id":session.id,"status":"starting","artifacts":[]}),
                downloaded: false,
                directory: store.run_path(&id)?.parent().unwrap().to_path_buf(),
                local_artifacts: BTreeMap::new(),
            };
            store.save_run(&run)?;
            output.stream(
                "evidence_starting",
                &json!({"id":id,"session_id":session.id}),
            )?;
            let manifest = match request(
                &session,
                json!({"method":"record.start","run_id":id,"max_seconds":args.max_seconds}),
            )
            .await
            {
                Ok(manifest) => manifest,
                Err(error) => {
                    if matches!(error.kind, ErrorKind::Usage | ErrorKind::Conflict) {
                        run.manifest["status"] = json!("incomplete");
                        run.manifest["stop_reason"] = json!("start_refused");
                        store.save_run(&run)?;
                    }
                    return Err(error.with_suggestion(format!("Inspect browser status, then run `repobox evidence stop {id} --json` to reconcile this exact capture; do not start a duplicate run.")));
                }
            };
            merge_manifest(&mut run, manifest)?;
            store.save_run(&run)?;
            output.stream_mutation(
                &run,
                Some(format!("repobox evidence stop {}", run.id)),
                None,
            )
        }
        EvidenceCommand::Stop(args) => {
            let mut run = store.run(&args.run, false)?;
            if cli.dry_run {
                return dry_run(
                    output,
                    "evidence stop",
                    &run.environment,
                    json!({"run_id":run.id}),
                );
            }
            let session = store.session(&run.session_id, false)?;
            let _lock = lock_path(&store.session_path(&session.id)?.with_extension("lock"))?;
            output.stream("evidence_finalizing", &json!({"id":run.id}))?;
            if matches!(
                run.manifest["status"].as_str(),
                Some("starting" | "recording")
            ) {
                // Recovery addresses the recorded browser directly. A new application
                // boot must not strand its retained manifests and artifacts.
                let manifest =
                    request(&session, json!({"method":"record.stop","run_id":run.id})).await?;
                merge_manifest(&mut run, manifest)?;
                store.save_run(&run)?;
            }
            download(&mut run, &session, output).await?;
            store.save_run(&run)?;
            output.stream_mutation(
                &run,
                None,
                Some(
                    "Artifacts are retained locally; a sealed recording cannot be resumed."
                        .to_owned(),
                ),
            )?;
            if run.manifest["status"] != "complete" {
                return Err(incomplete(&run.id));
            }
            Ok(())
        }
        EvidenceCommand::Screenshot(args) => {
            let mut run = store.run(&args.run, false)?;
            bounded_text(args.label.as_deref(), 500)?;
            if cli.dry_run {
                return dry_run(
                    output,
                    "evidence screenshot",
                    &run.environment,
                    json!({"run_id":run.id}),
                );
            }
            let session = store.session(&run.session_id, false)?;
            let _lock = lock_path(&store.session_path(&session.id)?.with_extension("lock"))?;
            validate_live_session(&context, &session).await?;
            let manifest = request(
                &session,
                json!({"method":"record.screenshot","run_id":run.id,"label":args.label}),
            )
            .await?;
            merge_manifest(&mut run, manifest)?;
            run.downloaded = false;
            store.save_run(&run)?;
            mutation(
                output,
                "evidence screenshot",
                &run,
                "The screenshot is retained in this run; stop the run to download it.",
            )
        }
        EvidenceCommand::Annotate(args) => {
            let run = store.run(&args.run, false)?;
            bounded_text(Some(&args.text), 500)?;
            if cli.dry_run {
                return dry_run(
                    output,
                    "evidence annotate",
                    &run.environment,
                    json!({"run_id":run.id,"duration_ms":args.duration_ms}),
                );
            }
            let session = store.session(&run.session_id, false)?;
            let _lock = lock_path(&store.session_path(&session.id)?.with_extension("lock"))?;
            validate_live_session(&context, &session).await?;
            let result=request(&session,json!({"method":"record.annotate","run_id":run.id,"text":args.text,"duration_ms":args.duration_ms})).await?;
            mutation(
                output,
                "evidence annotate",
                &result,
                "The caption expires automatically; captured video frames cannot be changed.",
            )
        }
        EvidenceCommand::Publish(args) => {
            let run = store.run(&args.run, false)?;
            if !run.downloaded || run.manifest["status"] != "complete" {
                return Err(incomplete(&run.id));
            }
            let mut manifest = run.manifest.clone();
            manifest["provenance"] = run.provenance.clone();
            manifest["label"] = json!(run.label);
            if !cli.dry_run {
                output.stream("evidence_publishing", &json!({"id":run.id,"pr":args.pr}))?;
            }
            let result = crate::evidence_publish::publish(
                &run.directory,
                &manifest,
                &args.pr,
                args.body_file.as_deref(),
                cli.dry_run,
            )
            .await?;
            if cli.dry_run {
                return output.data("evidence publish", &result);
            }
            output.stream_mutation(&result,None,Some("The comment and attachments are published to GitHub; remove the exact returned comment through GitHub if needed.".to_owned()))?;
            if result["status"] == "partial" {
                return Err(RepoboxError::new(ErrorKind::Runtime,"evidence_publish_partial","GitHub created the evidence comment but some attachments are missing.").with_suggestion("Inspect the returned comment URL; repeating this run reconciles it without creating a duplicate."));
            }
            Ok(())
        }
    }
}

async fn request(session: &BrowserSession, mut value: Value) -> Result<Value> {
    value["request_id"] = json!(Uuid::new_v4());
    runtime::request(&session.sandbox_id, &session.id, &value).await
}
fn daytona_record(context: &WorkspaceContext, environment: &str) -> Result<HostedRecord> {
    let record = hosted_record_for(context, environment)?.ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::NotFound,
            "browser_sandbox_not_found",
            "No existing hosted sandbox is recorded for this environment.",
        )
        .with_suggestion(
            "Start the intended stack with `repobox stack up --runtime daytona` first.",
        )
    })?;
    if record.provider != "daytona" {
        return Err(usage(
            "browser_runtime_unsupported",
            "Browser capture currently requires an existing Daytona stack.",
        ));
    }
    Ok(record)
}
async fn ensure_running(
    context: &WorkspaceContext,
    environment: &str,
    record: &HostedRecord,
) -> Result<()> {
    let phase = daytona_runtime(context, environment)
        .sandbox_phase(record)
        .await?;
    if phase != repobox_runtime_daytona::SandboxPhase::Running {
        return Err(RepoboxError::new(ErrorKind::Conflict,"browser_sandbox_stopped","The Daytona sandbox is not running; browser sessions cannot survive sandbox stop/start.").with_suggestion("Resume the stack, then open a new browser session. Existing sealed artifacts remain on disk."));
    }
    Ok(())
}
async fn validate_live_session(
    context: &WorkspaceContext,
    session: &BrowserSession,
) -> Result<HostedRecord> {
    let record = daytona_record(context, &session.environment)?;
    if session.status == "closed"
        || session.workspace_id != context.config.workspace.id.to_string()
        || record.sandbox_id.as_deref() != Some(&session.sandbox_id)
        || record.boot_command_id != session.boot_command_id
    {
        return Err(RepoboxError::new(
            ErrorKind::Conflict,
            "browser_session_stale",
            "This session belongs to a closed browser or a different sandbox launch.",
        )
        .with_suggestion(
            "Open a new browser session; do not resume an old recording across sandbox launches.",
        ));
    }
    ensure_running(context, &session.environment, &record).await?;
    Ok(record)
}
fn merge_manifest(run: &mut EvidenceRun, manifest: Value) -> Result<()> {
    if manifest["id"] != run.id
        || manifest["session_id"] != run.session_id
        || manifest["schema_version"] != 1
        || !matches!(
            manifest["status"].as_str(),
            Some("recording" | "complete" | "incomplete")
        )
    {
        return Err(state_error(
            "worker returned a mismatched evidence manifest",
        ));
    }
    if !manifest["artifacts"].is_array() {
        return Err(state_error("worker manifest lacks artifacts"));
    }
    run.manifest = manifest;
    Ok(())
}
async fn download(run: &mut EvidenceRun, session: &BrowserSession, output: &Output) -> Result<()> {
    let artifacts = run.manifest["artifacts"]
        .as_array()
        .ok_or_else(|| state_error("missing artifact list"))?;
    if artifacts.len() > 50 {
        return Err(state_error("run exceeds 50 artifact limit"));
    }
    for artifact in artifacts {
        let name = artifact["filename"]
            .as_str()
            .ok_or_else(|| state_error("artifact filename missing"))?;
        validate_filename(name)?;
        let destination = run.directory.join(name);
        if !verified_artifact(&destination, artifact)? {
            let part = run
                .directory
                .join(format!(".{name}.{}.part", Uuid::new_v4()));
            let result =
                runtime::fetch(&session.sandbox_id, &session.id, &run.id, name, &part).await;
            if let Err(error) = result {
                let _ = fs::remove_file(&part);
                return Err(error);
            }
            if !verified_artifact(&part, artifact)? {
                let _ = fs::remove_file(&part);
                return Err(RepoboxError::new(
                    ErrorKind::Conflict,
                    "evidence_checksum_mismatch",
                    "Downloaded artifact does not match the sealed run manifest.",
                ));
            }
            private_file(&part)?;
            fs::rename(&part, &destination)?;
        }
        run.local_artifacts
            .insert(name.to_owned(), destination.clone());
        output.stream(
            "evidence_downloaded",
            &json!({"run_id":run.id,"path":destination,"sha256":artifact["sha256"]}),
        )?;
    }
    run.downloaded = true;
    Ok(())
}
fn verified_artifact(path: &Path, artifact: &Value) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let expected = artifact["bytes"]
        .as_u64()
        .ok_or_else(|| state_error("artifact byte count missing"))?;
    if expected > 1_000_000_000 {
        return Err(state_error("artifact exceeds one gigabyte download limit"));
    }
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(state_error(
            "artifact must be a regular file, not a symlink",
        ));
    }
    if metadata.len() != expected {
        return Ok(false);
    }
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(artifact["sha256"].as_str() == Some(hex::encode(hash.finalize()).as_str()))
}
fn validate_filename(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 160
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_- .".contains(&b))
        || !Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| matches!(e, "png" | "mp4"))
    {
        return Err(state_error("invalid evidence artifact filename"));
    }
    Ok(())
}
fn validate_action_args(args: &[String], stdin: bool) -> Result<()> {
    let Some(action) = args.first().map(String::as_str) else {
        return Err(usage(
            "browser_action_invalid",
            "Supply an action after --.",
        ));
    };
    if !matches!(
        action,
        "goto"
            | "snapshot"
            | "click"
            | "dblclick"
            | "hover"
            | "check"
            | "uncheck"
            | "fill"
            | "type"
            | "press"
            | "select"
            | "scroll"
            | "wait"
            | "get"
    ) {
        return Err(usage(
            "browser_action_invalid",
            "Unsupported action. Run `repobox browser exec --help` for the action grammar.",
        ));
    }
    if stdin && (!matches!(action, "fill" | "type") || args.len() != 2) {
        return Err(usage(
            "browser_stdin_invalid",
            "--stdin requires `-- fill SELECTOR` or `-- type SELECTOR`, without a value argument.",
        ));
    }
    if args.iter().map(String::len).sum::<usize>() > 65536 {
        return Err(usage(
            "browser_action_invalid",
            "Action arguments exceed 64 KiB.",
        ));
    }
    Ok(())
}
async fn read_action_stdin() -> Result<String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(usage(
            "browser_stdin_required",
            "Pipe a value to --stdin; interactive credential prompts are not used here.",
        ));
    }
    let input = File::from(stdin.as_fd().try_clone_to_owned()?);
    read_action_input(input).await
}

struct NonblockingInput {
    file: File,
    original_flags: nix::fcntl::OFlag,
}
impl NonblockingInput {
    fn new(file: File) -> Result<Self> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let flags = fcntl(&file, FcntlArg::F_GETFL).map_err(std::io::Error::from)?;
        let original_flags = OFlag::from_bits_truncate(flags);
        fcntl(&file, FcntlArg::F_SETFL(original_flags | OFlag::O_NONBLOCK))
            .map_err(std::io::Error::from)?;
        Ok(Self {
            file,
            original_flags,
        })
    }
}
impl Drop for NonblockingInput {
    fn drop(&mut self) {
        // Duplication shares descriptor flags with the caller's stdin; restore them on cancellation too.
        let _ = nix::fcntl::fcntl(
            &self.file,
            nix::fcntl::FcntlArg::F_SETFL(self.original_flags),
        );
    }
}
async fn read_action_input(input: File) -> Result<String> {
    let mut input = NonblockingInput::new(input)?;
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        match input.file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                bytes.extend_from_slice(&buffer[..count]);
                if bytes.len() > 65536 {
                    return Err(usage(
                        "browser_stdin_too_large",
                        "Browser stdin exceeds 64 KiB.",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                // Unlike a blocking stdin task, this await can be dropped on SIGINT,
                // with no detached reader keeping process shutdown alive.
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut value = String::from_utf8(bytes)
        .map_err(|_| usage("browser_stdin_invalid", "Browser stdin must be UTF-8 text."))?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    Ok(value)
}
fn bounded_text(value: Option<&str>, limit: usize) -> Result<()> {
    if value.is_some_and(|v| v.len() > limit) {
        return Err(usage(
            "evidence_text_too_long",
            format!("Text must be at most {limit} bytes."),
        ));
    }
    Ok(())
}
fn exact_id(id: &str, prefix: &str) -> Result<()> {
    if id
        .strip_prefix(prefix)
        .and_then(|s| Uuid::parse_str(s).ok())
        .is_none_or(|u| format!("{prefix}{u}") != id)
    {
        return Err(usage(
            "browser_exact_id_required",
            format!("Expected a canonical {prefix}UUID; symbolic names are read-only."),
        ));
    }
    Ok(())
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            RepoboxError::new(
                ErrorKind::NotFound,
                "browser_state_not_found",
                format!("No record at {}", path.display()),
            )
        } else {
            e.into()
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|_| state_error("invalid browser evidence state JSON"))
}
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| state_error("state path has no parent"))?;
    private_dir(parent)?;
    let temporary = parent.join(format!(".{}.tmp", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|_| state_error("could not serialize browser state"))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path)?;
    Ok(())
}
fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
fn private_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    let _ = path;
    Ok(())
}
struct SessionLock(File);
impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
fn lock_path(path: &Path) -> Result<SessionLock> {
    private_dir(path.parent().unwrap())?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.try_lock().map_err(|_| {
        RepoboxError::new(
            ErrorKind::Conflict,
            "browser_session_busy",
            "Another command owns this browser session. Inspect its outcome before retrying.",
        )
    })?;
    Ok(SessionLock(file))
}
fn dry_run(output: &Output, operation: &str, environment: &str, details: Value) -> Result<()> {
    output.data(operation,&json!({"operation":operation,"environment":environment,"dry_run":true,"details":details,"provider_calls":[],"mutated":false}))
}
fn mutation<T: Serialize>(output: &Output, command: &str, value: &T, reason: &str) -> Result<()> {
    output.mutation(
        command,
        value,
        &serde_json::to_string_pretty(value)
            .map_err(|_| state_error("could not serialize result"))?,
        None,
        Some(reason.to_owned()),
    )
}
fn usage(code: &str, message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(ErrorKind::Usage, code, message)
}
fn state_error(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(ErrorKind::Conflict, "browser_state_invalid", message)
}
fn incomplete(id: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "evidence_incomplete",
        format!("Evidence {id} is not complete and downloaded."),
    )
    .with_suggestion(format!(
        "Run `repobox evidence stop {id} --json`, then inspect the manifest before publishing."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stalled_input_is_cancellable_and_restores_descriptor_flags() {
        use nix::fcntl::{FcntlArg, fcntl};
        let (reader, writer) = nix::unistd::pipe().unwrap();
        let reader = File::from(reader);
        let observer = reader.try_clone().unwrap();
        let original_flags = fcntl(&observer, FcntlArg::F_GETFL).unwrap();
        // Bound even a regression to synchronous reading: the OS thread eventually
        // closes the pipe, independently of this single-threaded Tokio runtime.
        let watchdog = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            drop(writer);
        });
        let result =
            tokio::time::timeout(Duration::from_millis(30), read_action_input(reader)).await;
        watchdog.join().unwrap();
        assert!(
            result.is_err(),
            "a stalled pipe must yield to cancellation before EOF"
        );
        assert_eq!(fcntl(&observer, FcntlArg::F_GETFL).unwrap(), original_flags);
    }

    #[tokio::test]
    async fn piped_input_preserves_text_and_bounds_size_without_echoing_it() {
        let (reader, writer) = nix::unistd::pipe().unwrap();
        let mut writer = File::from(writer);
        writer.write_all("secret é\r\n".as_bytes()).unwrap();
        drop(writer);
        assert_eq!(
            read_action_input(File::from(reader)).await.unwrap(),
            "secret é"
        );
        let mut oversized = tempfile::tempfile().unwrap();
        oversized.write_all(&vec![b'x'; 65537]).unwrap();
        std::io::Seek::rewind(&mut oversized).unwrap();
        let error = read_action_input(oversized).await.unwrap_err();
        assert_eq!(error.code, "browser_stdin_too_large");
        assert!(!error.message.contains("xxxx"));
    }

    #[test]
    fn ids_and_artifacts_cannot_escape_state() {
        for id in [
            "latest",
            "../x",
            "bs_../../x",
            "bs_018f6f4e704070008000000000000001",
        ] {
            assert!(exact_id(id, "bs_").is_err());
        }
        assert!(exact_id("bs_018f6f4e-7040-7000-8000-000000000001", "bs_").is_ok());
        for file in [
            "../secret.png",
            "/a.mp4",
            ".profile.png",
            "a/b.png",
            "cookies.json",
        ] {
            assert!(validate_filename(file).is_err());
        }
        assert!(validate_filename("screenshot-01.png").is_ok());
    }
    #[test]
    fn artifact_download_verifies_digest_and_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("frame.png");
        fs::write(&file, b"sample").unwrap();
        let artifact = json!({"bytes":6,"sha256":hex::encode(Sha256::digest(b"sample"))});
        assert!(verified_artifact(&file, &artifact).unwrap());
        fs::write(&file, b"broken").unwrap();
        assert!(!verified_artifact(&file, &artifact).unwrap());
        #[cfg(unix)]
        {
            let link = dir.path().join("link.png");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(verified_artifact(&link, &artifact).is_err());
        }
    }
    #[test]
    fn mutation_lock_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let lock = lock_path(&path).unwrap();
        let _inherited = lock.0.try_clone().unwrap();
        assert!(lock_path(&path).is_err());
        drop(lock);
        assert!(lock_path(&path).is_ok());
    }
    #[test]
    fn secret_input_requires_fill_or_type_without_argv_value() {
        assert!(validate_action_args(&["fill".into(), "label=Password".into()], true).is_ok());
        assert!(
            validate_action_args(
                &["fill".into(), "label=Password".into(), "secret".into()],
                true
            )
            .is_err()
        );
        assert!(validate_action_args(&["click".into(), "button".into()], true).is_err());
    }
    #[test]
    fn private_state_roundtrip_and_latest_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            root: dir.path().to_path_buf(),
        };
        let id = format!("bs_{}", Uuid::now_v7());
        let path = store.session_path(&id).unwrap();
        write_json(&path, &json!({"id":id,"created_at":"2026-09-21"})).unwrap();
        assert_eq!(
            store
                .resolve("latest", "sessions", "session.json", true)
                .unwrap(),
            id
        );
        assert!(
            store
                .resolve("latest", "sessions", "session.json", false)
                .is_err()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
