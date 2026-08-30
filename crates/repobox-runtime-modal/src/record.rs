use std::collections::BTreeMap;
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

use crate::sidecar::{IDLE_TIMEOUT_SECONDS, TTL_SECONDS};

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
}

impl HostedRecord {
    pub fn reservation(name: impl Into<String>, workspace_id: Uuid, environment: &str) -> Self {
        let launched_at = Utc::now();
        Self {
            schema_version: 1,
            sandbox_id: None,
            sandbox_name: name.into(),
            workspace_id: workspace_id.to_string(),
            environment: environment.to_owned(),
            host_id: host_id(),
            launched_at,
            expires_at: launched_at + Duration::hours(6),
            ttl_seconds: TTL_SECONDS,
            idle_timeout_seconds: IDLE_TIMEOUT_SECONDS,
            provider: "modal".to_owned(),
            tunnels: BTreeMap::new(),
            ready_at: None,
            db_mode: None,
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

pub fn record_dir(paths: &RepoboxPaths, workspace_id: Uuid, environment: &str) -> PathBuf {
    paths
        .workspace_state(workspace_id, environment)
        .join("hosted/modal")
}

pub fn record_path(
    paths: &RepoboxPaths,
    workspace_id: Uuid,
    environment: &str,
    launch_id: &str,
) -> PathBuf {
    record_dir(paths, workspace_id, environment).join(format!("{launch_id}.json"))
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
    workspace_id: Uuid,
    environment: &str,
) -> Result<Vec<(String, PathBuf, HostedRecord)>> {
    let entries = match fs::read_dir(record_dir(paths, workspace_id, environment)) {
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
            "could not write the hosted Modal record with mode 0600: {error}"
        ))
    } else {
        error.into()
    }
}
