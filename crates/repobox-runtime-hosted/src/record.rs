use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use repobox_core::paths::RepoboxPaths;
use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::lock::CheckoutLockRef;

/// Wall-clock TTL handed to the provider at create, in seconds.
///
/// Modal's `Sandbox.create(timeout=…)`; moved here from the Modal sidecar
/// because the record's `expires_at` and `ttl_seconds` must describe the same
/// TTL and both are written here. A provider whose control plane takes a
/// different TTL overrides both on the record it writes.
pub const TTL_SECONDS: u64 = 21_600;
/// Idle timeout handed to the provider at create, in seconds.
pub const IDLE_TIMEOUT_SECONDS: u64 = 7_200;

/// `expires_at` and `ttl_seconds` must describe the same TTL as the one handed
/// to `Sandbox.create`, so both derive from `TTL_SECONDS` rather than restating
/// "6 hours". The bound keeps the conversion to `chrono`'s signed unit exact.
const _: () = assert!(TTL_SECONDS <= i64::MAX.cast_unsigned());
const TTL_SECONDS_SIGNED: i64 = TTL_SECONDS.cast_signed();

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HostedRecord {
    pub schema_version: u32,
    pub sandbox_id: Option<String>,
    pub sandbox_name: String,
    pub workspace_id: String,
    pub environment: String,
    pub host_id: String,
    pub launched_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub ttl_seconds: u64,
    pub idle_timeout_seconds: u64,
    pub provider: String,
    pub tunnels: BTreeMap<String, String>,
    /// When a host-side probe first observed HTTP 200 on `{gateway}/api-health`.
    ///
    /// `None` on records written before the readiness gate shipped, and on a
    /// `--detach` launch that deliberately skipped the gate. Once set, a later
    /// non-200 is `unhealthy` rather than `starting` (ADR 0001 §5).
    #[serde(default)]
    pub ready_at: Option<DateTime<Utc>>,
    /// The data plane this launch actually baked: `postgres` for an in-sandbox
    /// server, `xata` for a host-provisioned branch.
    ///
    /// Read surfaces need it because the manifest default (often `shared`)
    /// describes preprod, which `--hosted modal` refuses — reporting the
    /// manifest default for a hosted stack would name the wrong database.
    /// `None` on records written before this field shipped.
    #[serde(default)]
    pub db_mode: Option<String>,
    /// The checkout lock this launch published, by fingerprint and nonce.
    ///
    /// The lock is checkout-scoped and this record is workspace+environment
    /// scoped, so without this the machine-wide reap could only find a lock by
    /// matching its environment — which two checkouts on one machine share.
    /// `None` on records written before this field shipped, and on those the
    /// reap releases no lock at all rather than guessing at one.
    #[serde(default)]
    pub checkout_lock: Option<CheckoutLockRef>,
    /// The sandbox ports this launch published a hostname for.
    ///
    /// Modal records answer from `tunnels`; a provider whose hostnames are
    /// derived rather than allocated records the port list it asked for, so a
    /// read surface can tell "9000 was never published" from "9000 answered
    /// nothing".
    #[serde(default)]
    pub ports: Vec<u16>,
    /// `{port: https origin}` for a provider with **stable** hostnames.
    ///
    /// Separate from `tunnels` because the two are different promises: a Modal
    /// tunnel is allocated per launch and dies with it, while a Daytona
    /// standard preview hostname is `{port}-{sandboxId}.<proxy-domain>` and
    /// survives every stop/start because the sandbox id is invariant.
    ///
    /// There is deliberately **no** `preview_token` field and there must never
    /// be one: the standard token rotates on every stop/start, so a persisted
    /// copy is a stale credential by the next resume — and it authenticates the
    /// web terminal and the toolbox API, which makes it shell access.
    #[serde(default)]
    pub preview_hosts: BTreeMap<String, String>,
    /// Whether the sandbox's stable hostname answers without a preview token.
    ///
    /// `false` by default and opt-in per launch: this stack's database holds
    /// preprod-derived data, so an openable hostname is a decision somebody
    /// makes rather than one a default makes for them.
    #[serde(default)]
    pub public: bool,
    /// The noVNC port a desktop launch probed, and how it was learned.
    ///
    /// Written by PR9. The source is recorded beside the port because a probed
    /// value and a documented default are not the same claim, and reporting a
    /// default as if it were a probe result is how a URL gets opened for a port
    /// nothing is listening on.
    #[serde(default)]
    pub desktop_port: Option<u16>,
    #[serde(default)]
    pub desktop_port_source: Option<String>,
    /// The start-contract revision the supervisor **this sandbox is running**
    /// was booted from.
    ///
    /// Recorded because the host checkout is not a proxy for it. A sandbox that
    /// booted a revision-2 supervisor keeps running that supervisor after the
    /// checkout advances to 3, and it wrote none of the relaunch snippets a
    /// restart re-executes — so a restart gated on the checkout's marker would
    /// pass, upload, and only then fail inside the sandbox, which is exactly
    /// the pre-upload refusal it promises not to do.
    ///
    /// `None` on records written before this field shipped, and on those a
    /// restart falls back to the checkout's marker and says so: an unknown boot
    /// contract is not evidence of a new one, but refusing every pre-existing
    /// sandbox outright would be a worse answer than the old behaviour.
    #[serde(default)]
    pub start_contract: Option<u32>,
    /// The lifecycle intervals this launch handed the control plane, in
    /// minutes, as they were actually sent.
    ///
    /// Recorded rather than recomputed from today's constants: a record written
    /// by a build with a different auto-stop window describes a sandbox that
    /// still behaves the old way, and a reaper that assumed otherwise would
    /// reason about a sandbox it cannot see.
    #[serde(default)]
    pub ttl_minutes: Option<i64>,
    #[serde(default)]
    pub auto_stop_minutes: Option<i64>,
    #[serde(default)]
    pub auto_archive_minutes: Option<i64>,
    #[serde(default)]
    pub auto_delete_minutes: Option<i64>,
    /// A `delete` the control plane accepted but nothing has yet observed
    /// complete.
    ///
    /// `delete(wait=False)` returns as soon as the request is accepted, and an
    /// accepted delete is **not** an observed absence. The record is kept with
    /// this set and the next pass's 404 is what deletes it.
    #[serde(default)]
    pub delete_requested: bool,
    /// `{repository name: the commit that repository is at inside the sandbox}`.
    ///
    /// The only source for a thin bundle's prerequisite, and it must stay that
    /// way. A thin bundle is `^prerequisite..snap` and is correct only if the
    /// sandbox really holds that commit; deriving the prerequisite from the
    /// worktree's own history instead would send a 5 MiB bundle to a sandbox
    /// that has never seen its base, and `git bundle verify` would be the
    /// first thing to notice.
    ///
    /// Empty on a record written before the sync shipped, and on a freshly
    /// created sandbox — which is exactly what makes a first boot standalone.
    /// Entries are the commits the sandbox *reported* after each apply, not
    /// the ones the host expected to send.
    #[serde(default)]
    pub synced_commits: BTreeMap<String, String>,
    /// The session and command this launch started the supervisor in.
    ///
    /// The pair is the whole supervisor axis: the sandbox being `started` says
    /// nothing about whether the stack inside it is alive, because nginx binds
    /// last and a supervisor that died at any earlier step leaves `:8080`
    /// answering 502 forever while the control plane reports a healthy
    /// sandbox. `get_session_command(session, command).exit_code` is what
    /// separates `running` from `exited(code)`, and these two fields are the
    /// only way a later `stack status` finds the session to ask about.
    ///
    /// Written **after** the supervisor starts, so a record that names a
    /// session is a record whose session exists. `None` on every record
    /// written before the boot shipped, and on a launch that never reached it.
    /// The host worktrees this launch staged, as it resolved them.
    ///
    /// Recorded because `stack sync` has no way to rediscover them and the
    /// consequences of guessing are silent. `--harness-root` is explicit by
    /// design — there is no environment fallback and no sibling search,
    /// because absent means "use the pinned tag", which is a different stack
    /// rather than a defaulted one. That design is right for a launch and
    /// wrong for a re-stage: a `stack sync` that re-resolved from scratch
    /// would quietly stop sending the harness the sandbox is running its SDK
    /// from, and the next boot would install the pinned tag over it.
    ///
    /// `None` on records written before this shipped, and on a launch that
    /// staged no harness at all.
    #[serde(default)]
    pub frontend_root: Option<PathBuf>,
    #[serde(default)]
    pub harness_root: Option<PathBuf>,
    #[serde(default)]
    pub boot_session_id: Option<String>,
    #[serde(default)]
    pub boot_command_id: Option<String>,
}

impl HostedRecord {
    /// A reservation record for `provider`, before any sandbox id exists.
    pub fn reservation_for(
        provider: &str,
        name: impl Into<String>,
        workspace_id: Uuid,
        environment: &str,
    ) -> Self {
        let launched_at = Utc::now();
        Self {
            schema_version: 1,
            sandbox_id: None,
            sandbox_name: name.into(),
            workspace_id: workspace_id.to_string(),
            environment: environment.to_owned(),
            host_id: host_id(),
            launched_at,
            expires_at: launched_at + Duration::seconds(TTL_SECONDS_SIGNED),
            ttl_seconds: TTL_SECONDS,
            idle_timeout_seconds: IDLE_TIMEOUT_SECONDS,
            provider: provider.to_owned(),
            tunnels: BTreeMap::new(),
            ready_at: None,
            db_mode: None,
            checkout_lock: None,
            ports: Vec::new(),
            preview_hosts: BTreeMap::new(),
            public: false,
            desktop_port: None,
            desktop_port_source: None,
            start_contract: None,
            ttl_minutes: None,
            auto_stop_minutes: None,
            auto_archive_minutes: None,
            auto_delete_minutes: None,
            delete_requested: false,
            synced_commits: BTreeMap::new(),
            frontend_root: None,
            harness_root: None,
            boot_session_id: None,
            boot_command_id: None,
        }
    }

    /// The `:8080` nginx gateway tunnel, https and query-free, once created.
    pub fn gateway_url(&self) -> Option<&str> {
        self.tunnels.get("8080").map(String::as_str)
    }

    /// The `:9000` `MinIO` presign tunnel, https and query-free, once created.
    pub fn minio_url(&self) -> Option<&str> {
        self.tunnels.get("9000").map(String::as_str)
    }
}

/// `{workspace_state}/hosted/<provider>` — one directory per provider, so a
/// record written by one runtime is never read as another's.
pub fn record_dir(
    paths: &RepoboxPaths,
    provider: &str,
    workspace_id: Uuid,
    environment: &str,
) -> PathBuf {
    paths
        .workspace_state(workspace_id, environment)
        .join("hosted")
        .join(provider)
}

/// The provider directories this environment's `hosted/` tree holds, sorted.
///
/// Read off the filesystem rather than from a fixed list of compiled
/// providers: a record written by a future provider must still be *visible* to
/// status, url and prune on a build that has no driver for it, because it
/// still describes a sandbox somebody is paying for.
fn record_providers(
    paths: &RepoboxPaths,
    workspace_id: Uuid,
    environment: &str,
) -> Result<Vec<String>> {
    let root = paths
        .workspace_state(workspace_id, environment)
        .join("hosted");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(record_io(error)),
    };
    let mut providers = Vec::new();
    for entry in entries {
        let entry = entry.map_err(record_io)?;
        if entry.file_type().map_err(record_io)?.is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            providers.push(name.to_owned());
        }
    }
    providers.sort();
    Ok(providers)
}

/// Every hosted record this workspace and environment holds, across every
/// provider, newest launch first.
///
/// This is the discovery half of the runtime seam: asking one provider's
/// runtime for its records answers only about that provider, which is how a
/// second runtime's live sandbox would become invisible to `status`, `url` and
/// `down`. An unreadable directory is an error and classifies nothing (ADR
/// 0001 §9's fail-closed rule); it never reads as "no records here".
pub fn list_records(
    paths: &RepoboxPaths,
    workspace_id: Uuid,
    environment: &str,
) -> Result<Vec<HostedRecord>> {
    let mut records = Vec::new();
    for provider in record_providers(paths, workspace_id, environment)? {
        records.extend(
            list_hosted_records(paths, &provider, workspace_id, environment)?
                .into_iter()
                .map(|(_, _, record)| record),
        );
    }
    records.sort_by_key(|record| std::cmp::Reverse(record.launched_at));
    Ok(records)
}

pub fn record_path(
    paths: &RepoboxPaths,
    provider: &str,
    workspace_id: Uuid,
    environment: &str,
    launch_id: &str,
) -> PathBuf {
    record_dir(paths, provider, workspace_id, environment).join(format!("{launch_id}.json"))
}

pub fn write_hosted_record(path: &Path, record: &HostedRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(record_io)?;
    }
    let temporary = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(record).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_record_encode_failed",
            error.to_string(),
        )
    })?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| {
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written.map_err(record_io)
}

/// Stamp the moment this launch first served HTTP 200 from the host.
pub fn mark_hosted_record_ready(path: &Path, record: &mut HostedRecord) -> Result<()> {
    record.ready_at = Some(Utc::now());
    write_hosted_record(path, record)
}

pub fn delete_hosted_record(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(record_io(error)),
    }
}

pub fn list_hosted_records(
    paths: &RepoboxPaths,
    provider: &str,
    workspace_id: Uuid,
    environment: &str,
) -> Result<Vec<(String, PathBuf, HostedRecord)>> {
    let entries = match fs::read_dir(record_dir(paths, provider, workspace_id, environment)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(record_io(error)),
    };
    let mut records = Vec::new();
    for entry in entries {
        let path = entry.map_err(record_io)?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let launch_id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        let record =
            serde_json::from_slice(&fs::read(&path).map_err(record_io)?).map_err(|error| {
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "hosted_record_decode_failed",
                    format!("could not decode {}: {error}", path.display()),
                )
            })?;
        records.push((launch_id, path, record));
    }
    Ok(records)
}

/// One hosted record file found by the machine-wide walk.
///
/// The launch id comes off the *filename*, never a decode: a record this build
/// cannot parse still proves its launch existed. Everything else about the
/// launch — its workspace, environment, sandbox id, TTL — lives in the body,
/// and a caller that needs those has to read and judge them itself.
#[derive(Clone, Debug)]
pub struct HostedRecordFile {
    pub launch_id: String,
    pub path: PathBuf,
}

/// Every hosted record file on this machine, in no particular order.
///
/// `list_hosted_records` answers for one workspace environment, which is the
/// wrong scope for a cleanup pass: the hosted state tree is shared by every
/// workspace and every checkout, so a pass that only knows its own
/// environment's records cannot tell another launch's live artifact from
/// debris. This walks `workspaces/<id>/<environment>/hosted/<provider>` instead.
///
/// `None` means the tree could not be enumerated, and a caller deciding what
/// to delete must then delete nothing: an unreadable directory is not an empty
/// one. For the secret sweep, reaping a live launch's plaintext bundle breaks
/// that launch while keeping an orphan only defers it to the next pass; for the
/// TTL reap, an empty-looking tree would report a clean machine it never
/// inspected.
pub fn walk_hosted_records(paths: &RepoboxPaths, provider: &str) -> Option<Vec<HostedRecordFile>> {
    let mut found = Vec::new();
    for workspace in subdirectories(&paths.state_dir.join("workspaces"))? {
        for environment in subdirectories(&workspace)? {
            collect_record_files(&environment.join("hosted").join(provider), &mut found)?;
        }
    }
    Some(found)
}

/// Every launch id that still holds a hosted record anywhere on this machine.
///
/// The ownership question the secret sweep asks, answered from the one walk
/// above so the sweep and the TTL reap can never disagree about which launches
/// this machine has records for.
pub fn recorded_launch_ids(paths: &RepoboxPaths, provider: &str) -> Option<HashSet<String>> {
    Some(
        walk_hosted_records(paths, provider)?
            .into_iter()
            .map(|record| record.launch_id)
            .collect(),
    )
}

fn collect_record_files(directory: &Path, found: &mut Vec<HostedRecordFile>) -> Option<()> {
    for entry in entries_or_absent(directory)? {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        if let Some(launch_id) = path.file_stem().and_then(|stem| stem.to_str()) {
            found.push(HostedRecordFile {
                launch_id: launch_id.to_owned(),
                path,
            });
        }
    }
    Some(())
}

fn subdirectories(directory: &Path) -> Option<Vec<PathBuf>> {
    let mut directories = Vec::new();
    for entry in entries_or_absent(directory)? {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => directories.push(entry.path()),
            Ok(_) => {}
            // Vanished between the listing and the stat: it holds no record.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(directories)
}

/// Entries of `directory`; an absent directory has none.
///
/// `None` for every other failure — a pass that decides what to delete must
/// never read an unreadable directory as an empty one.
fn entries_or_absent(directory: &Path) -> Option<Vec<fs::DirEntry>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    entries.map(io::Result::ok).collect()
}

pub fn host_id() -> String {
    let raw = fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "unknown-host".to_owned());
    hex::encode(&Sha256::digest(raw.as_bytes())[..16])
}

fn record_io(error: io::Error) -> RepoboxError {
    if error.kind() == io::ErrorKind::PermissionDenied {
        StackErrorCode::HostedRecordPermission.error(format!(
            "could not write the hosted launch record with mode 0600: {error}"
        ))
    } else {
        error.into()
    }
}
