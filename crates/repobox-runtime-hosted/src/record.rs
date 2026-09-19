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
