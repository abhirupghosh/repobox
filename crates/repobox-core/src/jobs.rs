use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{ErrorKind, RepoboxError, Result};

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Initialize,
    EnvironmentCreate,
    EnvironmentDelete,
    EnvironmentPull,
    EnvironmentPrune,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Running,
    Degraded,
    Succeeded,
    Failed,
    Canceled,
}

impl JobStatus {
    pub const fn terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Canceled)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct JobStep {
    pub name: String,
    pub status: StepStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub resource: Value,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct JobRecord {
    pub schema_version: u32,
    pub id: Uuid,
    pub sequence: u64,
    pub kind: JobKind,
    pub status: JobStatus,
    pub project_id: Uuid,
    pub environment: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub steps: Vec<JobStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl JobRecord {
    pub fn new(
        kind: JobKind,
        project_id: Uuid,
        environment: impl Into<String>,
        steps: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let now = Utc::now();
        Self {
            schema_version: 1,
            id: Uuid::now_v7(),
            sequence: 0,
            kind,
            status: JobStatus::Pending,
            project_id,
            environment: environment.into(),
            created_at: now,
            updated_at: now,
            steps: steps
                .into_iter()
                .map(|name| JobStep {
                    name: name.into(),
                    status: StepStatus::Pending,
                    attempts: 0,
                    message: None,
                    resource: Value::Null,
                })
                .collect(),
            error_code: None,
        }
    }

    pub fn update_step(
        &mut self,
        name: &str,
        status: StepStatus,
        message: Option<String>,
    ) -> Result<()> {
        let step = self
            .steps
            .iter_mut()
            .find(|step| step.name == name)
            .ok_or_else(|| {
                RepoboxError::new(
                    ErrorKind::NotFound,
                    "job_step_not_found",
                    format!("job step `{name}` does not exist"),
                )
            })?;
        if status == StepStatus::Running {
            step.attempts += 1;
        }
        step.status = status;
        step.message = message;
        self.sequence += 1;
        self.updated_at = Utc::now();
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct JobStore {
    path: PathBuf,
}

trait DurableFile: Write {
    fn sync_all_durable(&self) -> std::io::Result<()>;
}

impl DurableFile for fs::File {
    fn sync_all_durable(&self) -> std::io::Result<()> {
        self.sync_all()
    }
}

trait DurableAppend {
    fn create_parent(&self, parent: &Path) -> std::io::Result<()>;
    fn open(&self, path: &Path) -> std::io::Result<Box<dyn DurableFile>>;
    fn sync_parent(&self, parent: &Path) -> std::io::Result<()>;
}

struct FilesystemDurableAppend;

impl DurableAppend for FilesystemDurableAppend {
    fn create_parent(&self, parent: &Path) -> std::io::Result<()> {
        fs::create_dir_all(parent)
    }

    fn open(&self, path: &Path) -> std::io::Result<Box<dyn DurableFile>> {
        Ok(Box::new(
            OpenOptions::new().create(true).append(true).open(path)?,
        ))
    }

    fn sync_parent(&self, parent: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        #[cfg(not(unix))]
        let _ = parent;
        Ok(())
    }
}

impl JobStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, job: &JobRecord) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let normalized;
        let job = if job.status == JobStatus::Succeeded && job.error_code.is_some() {
            normalized = JobRecord {
                error_code: None,
                ..job.clone()
            };
            &normalized
        } else {
            job
        };
        serde_json::to_writer(&mut file, job).map_err(|error| {
            RepoboxError::new(ErrorKind::Runtime, "job_encode_failed", error.to_string())
        })?;
        file.write_all(b"\n")?;
        file.sync_data()?;
        Ok(())
    }

    /// Append a destructive-operation checkpoint and make both the record and
    /// its containing directory durable before the next provider side effect.
    pub fn append_fsynced(&self, job: &JobRecord) -> Result<()> {
        self.append_fsynced_with(job, &FilesystemDurableAppend)
    }

    fn append_fsynced_with(&self, job: &JobRecord, durable: &dyn DurableAppend) -> Result<()> {
        let parent = self.path.parent();
        if let Some(parent) = parent {
            durable.create_parent(parent)?;
        }
        let mut file = durable.open(&self.path)?;
        serde_json::to_writer(&mut file, job).map_err(|error| {
            RepoboxError::new(ErrorKind::Runtime, "job_encode_failed", error.to_string())
        })?;
        file.write_all(b"\n")?;
        file.flush()?;
        file.sync_all_durable()?;
        if let Some(parent) = parent {
            durable.sync_parent(parent)?;
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<JobRecord>> {
        let file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        };
        let mut latest = std::collections::BTreeMap::new();
        for (index, line) in BufReader::new(file).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let mut record: JobRecord = serde_json::from_str(&line).map_err(|error| {
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "job_ledger_corrupt",
                    format!("invalid job ledger record on line {}: {error}", index + 1),
                )
            })?;
            if record.status == JobStatus::Succeeded {
                record.error_code = None;
            }
            latest.insert(record.id, record);
        }
        let mut records: Vec<_> = latest.into_values().collect();
        records.sort_by_key(|record| record.created_at);
        Ok(records)
    }

    pub fn get(&self, id: Uuid) -> Result<JobRecord> {
        self.list()?
            .into_iter()
            .find(|record| record.id == id)
            .ok_or_else(|| {
                RepoboxError::new(
                    ErrorKind::NotFound,
                    "job_not_found",
                    format!("job `{id}` was not found"),
                )
            })
    }

    pub fn latest(&self) -> Result<JobRecord> {
        self.list()?.pop().ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::NotFound,
                "job_not_found",
                "no Repobox jobs exist",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum FailAt {
        Write,
        Flush,
        FileSync,
        DirectorySync,
    }

    struct FaultState {
        fail_at: Option<FailAt>,
        events: Vec<&'static str>,
        bytes: Vec<u8>,
    }

    struct FaultFile(Arc<Mutex<FaultState>>);

    impl Write for FaultFile {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            let mut state = self.0.lock().unwrap();
            if !state.events.contains(&"write") {
                state.events.push("write");
            }
            if state.fail_at == Some(FailAt::Write) {
                return Err(std::io::Error::other("injected write failure"));
            }
            state.bytes.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.events.push("flush");
            if state.fail_at == Some(FailAt::Flush) {
                return Err(std::io::Error::other("injected flush failure"));
            }
            Ok(())
        }
    }

    impl DurableFile for FaultFile {
        fn sync_all_durable(&self) -> std::io::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.events.push("file_sync");
            if state.fail_at == Some(FailAt::FileSync) {
                return Err(std::io::Error::other("injected file sync failure"));
            }
            Ok(())
        }
    }

    struct FaultDurability(Arc<Mutex<FaultState>>);

    impl FaultDurability {
        fn new(fail_at: Option<FailAt>) -> Self {
            Self(Arc::new(Mutex::new(FaultState {
                fail_at,
                events: Vec::new(),
                bytes: Vec::new(),
            })))
        }
    }

    impl DurableAppend for FaultDurability {
        fn create_parent(&self, _parent: &Path) -> std::io::Result<()> {
            self.0.lock().unwrap().events.push("create_parent");
            Ok(())
        }

        fn open(&self, _path: &Path) -> std::io::Result<Box<dyn DurableFile>> {
            self.0.lock().unwrap().events.push("open");
            Ok(Box::new(FaultFile(Arc::clone(&self.0))))
        }

        fn sync_parent(&self, _parent: &Path) -> std::io::Result<()> {
            let mut state = self.0.lock().unwrap();
            state.events.push("directory_sync");
            if state.fail_at == Some(FailAt::DirectorySync) {
                return Err(std::io::Error::other("injected directory sync failure"));
            }
            Ok(())
        }
    }

    #[test]
    fn ledger_returns_latest_snapshot_per_job() {
        let temp = tempfile::tempdir().unwrap();
        let store = JobStore::new(temp.path().join("jobs.jsonl"));
        let mut job = JobRecord::new(
            JobKind::EnvironmentCreate,
            Uuid::new_v4(),
            "feature",
            ["create_branch"],
        );
        store.append(&job).unwrap();
        job.status = JobStatus::Running;
        job.update_step("create_branch", StepStatus::Running, None)
            .unwrap();
        store.append(&job).unwrap();
        let jobs = store.list().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, JobStatus::Running);
        assert_eq!(jobs[0].steps[0].attempts, 1);
    }

    #[test]
    fn succeeded_legacy_records_never_expose_stale_error_codes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("jobs.jsonl");
        let store = JobStore::new(&path);
        let mut job = JobRecord::new(
            JobKind::EnvironmentCreate,
            Uuid::new_v4(),
            "feature",
            ["create_branch"],
        );
        job.status = JobStatus::Succeeded;
        job.error_code = Some("planetscale_import_failed".to_owned());

        fs::write(&path, format!("{}\n", serde_json::to_string(&job).unwrap())).unwrap();

        let loaded = store.get(job.id).unwrap();
        assert_eq!(loaded.status, JobStatus::Succeeded);
        assert_eq!(loaded.error_code, None);

        store.append(&job).unwrap();
        let last_line = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_owned();
        assert!(!last_line.contains("error_code"));
    }

    #[test]
    fn append_fsynced_does_not_acknowledge_before_file_and_directory_sync() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("state/jobs");
        let path = nested.join("jobs.jsonl");
        let store = JobStore::new(&path);
        let job = JobRecord::new(
            JobKind::EnvironmentPrune,
            Uuid::new_v4(),
            "stack-prune:xata:org/project:preprod",
            ["branch-id"],
        );

        let successful = FaultDurability::new(None);
        store.append_fsynced_with(&job, &successful).unwrap();
        let successful = successful.0.lock().unwrap();
        assert_eq!(
            successful.events,
            [
                "create_parent",
                "open",
                "write",
                "flush",
                "file_sync",
                "directory_sync"
            ]
        );
        assert_eq!(successful.bytes.last(), Some(&b'\n'));
        drop(successful);

        for fail_at in [
            FailAt::Write,
            FailAt::Flush,
            FailAt::FileSync,
            FailAt::DirectorySync,
        ] {
            let injected = FaultDurability::new(Some(fail_at));
            assert!(store.append_fsynced_with(&job, &injected).is_err());
            let events = &injected.0.lock().unwrap().events;
            let failed = match fail_at {
                FailAt::Write => "write",
                FailAt::Flush => "flush",
                FailAt::FileSync => "file_sync",
                FailAt::DirectorySync => "directory_sync",
            };
            assert_eq!(
                events.last(),
                Some(&failed),
                "no later stage runs after {fail_at:?}"
            );
        }

        store.append_fsynced(&job).unwrap();

        // A fresh descriptor observes the complete newline-delimited record;
        // append_fsynced returns only after flush, file fsync, then directory fsync.
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert_eq!(store.get(job.id).unwrap(), job);
        assert!(nested.is_dir());
    }
}
