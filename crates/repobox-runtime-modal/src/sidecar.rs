use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::allowlist::SECRET_FILE_ENV;

const SIDECAR_PATH_ENV: &str = "REPOBOX_MODAL_SIDECAR";
const EMBEDDED_SIDECAR: &str = include_str!("../python/modal_sidecar.py");
const EMBEDDED_IMAGE: &str = include_str!("../python/image.py");
pub const TTL_SECONDS: u64 = 21_600;
pub const IDLE_TIMEOUT_SECONDS: u64 = 7_200;

pub async fn invoke(verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
    invoke_with_secret_file(verb, request, None).await
}

pub async fn invoke_with_secret_file(
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
) -> Result<serde_json::Value> {
    let payload = serde_json::to_vec(request).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_sidecar_encode_failed",
            error.to_string(),
        )
    })?;
    let mut command = sidecar_command(verb)?;
    if let Some(path) = secret_file {
        command.env(SECRET_FILE_ENV, path);
    }
    command
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let result = run_sidecar(verb, command, &payload).await;
    if let Some(path) = secret_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

async fn run_sidecar(
    verb: &str,
    mut command: Command,
    payload: &[u8],
) -> Result<serde_json::Value> {
    let mut child = command.spawn().map_err(|error| {
        StackErrorCode::HostedSdkUnavailable.error(
            if error.kind() == std::io::ErrorKind::NotFound {
                "uv is not installed on PATH".to_owned()
            } else {
                format!("could not start the Modal sidecar: {error}")
            },
        )
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload).await?;
        stdin.shutdown().await?;
    }
    let output = child.wait_with_output().await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    if let Ok(response) = serde_json::from_str::<serde_json::Value>(line)
        && response.get("ok") == Some(&serde_json::Value::Bool(true))
    {
        return Ok(response);
    }
    let detail = serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("uv, Python 3.12, or the Modal SDK could not run `{verb}`"));
    Err(StackErrorCode::HostedSdkUnavailable.error(detail))
}

fn sidecar_command(verb: &str) -> Result<Command> {
    if let Some(path) = std::env::var_os(SIDECAR_PATH_ENV) {
        let path = PathBuf::from(path);
        if path.is_file() {
            let mut command = Command::new(path);
            command.arg(verb);
            return Ok(command);
        }
        return Err(StackErrorCode::HostedSdkUnavailable.error(format!(
            "hosted Modal sidecar `{}` is missing",
            path.display()
        )));
    }
    let script = resolve_sidecar_script()?;
    let mut command = Command::new("uv");
    command
        .args(["run", "--with", "modal", "--python", "3.12"])
        .arg(script)
        .arg(verb);
    Ok(command)
}

fn resolve_sidecar_script() -> Result<PathBuf> {
    resolve_sidecar_script_from(&sidecar_search_paths(), &embedded_sidecar_cache_dir())
}

fn sidecar_search_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py")];
    if let Ok(executable) = std::env::current_exe()
        && let Some(parent) = executable.parent()
    {
        paths.push(parent.join("modal_sidecar.py"));
        paths.push(parent.join("python/modal_sidecar.py"));
        if let Some(prefix) = parent.parent() {
            paths.push(prefix.join("share/repobox/python/modal_sidecar.py"));
        }
    }
    paths
}

fn embedded_sidecar_cache_dir() -> PathBuf {
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(cache).join("repobox/modal-sidecar");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".cache/repobox/modal-sidecar");
    }
    std::env::temp_dir().join("repobox-modal-sidecar")
}

fn resolve_sidecar_script_from(candidates: &[PathBuf], cache_dir: &Path) -> Result<PathBuf> {
    if let Some(path) = candidates.iter().find(|path| path.is_file()) {
        return Ok(path.clone());
    }
    materialize_embedded_sidecar(cache_dir)
}

fn materialize_embedded_sidecar(directory: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(directory).map_err(sidecar_cache_error)?;
    let digest = Sha256::digest(EMBEDDED_SIDECAR.as_bytes());
    let path = directory.join(format!("modal_sidecar-{}.py", hex::encode(&digest[..16])));
    if path.is_file() {
        write_embedded_image(directory)?;
        return Ok(path);
    }
    let temporary = directory.join(format!(
        "modal_sidecar-{}.tmp-{}",
        hex::encode(&digest[..16]),
        uuid::Uuid::new_v4()
    ));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(EMBEDDED_SIDECAR.as_bytes())?;
        file.sync_all()?;
        match std::fs::rename(&temporary, &path) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                if path.is_file() { Ok(()) } else { Err(error) }
            }
        }
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(sidecar_cache_error)?;
    write_embedded_image(directory)?;
    Ok(path)
}

fn write_embedded_image(directory: &Path) -> Result<()> {
    let path = directory.join("image.py");
    if std::fs::read_to_string(&path).ok().as_deref() == Some(EMBEDDED_IMAGE) {
        return Ok(());
    }
    let temporary = directory.join(format!("image-{}.tmp", uuid::Uuid::new_v4()));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(EMBEDDED_IMAGE.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written.map_err(sidecar_cache_error)
}

fn sidecar_cache_error(error: std::io::Error) -> repobox_core::RepoboxError {
    StackErrorCode::HostedSdkUnavailable
        .error(format!("could not cache the hosted Modal sidecar: {error}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        EMBEDDED_IMAGE, EMBEDDED_SIDECAR, materialize_embedded_sidecar, resolve_sidecar_script,
        resolve_sidecar_script_from,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    #[test]
    fn source_tree_sidecar_is_preferred_when_present() {
        let script = resolve_sidecar_script().expect("resolve sidecar");
        assert_eq!(
            script,
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py")
        );
    }

    #[test]
    fn packaged_install_materializes_embedded_sidecar_when_search_paths_miss() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("does-not-exist.py");
        let cache = directory.path().join("cache");
        let path = resolve_sidecar_script_from(&[missing], &cache).expect("materialize sidecar");
        assert!(path.starts_with(&cache));
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents, EMBEDDED_SIDECAR);
        assert!(contents.contains("Sandbox.create"));
        assert!(contents.contains("encrypted_ports=[8080, 9000]"));
        let image = cache.join("image.py");
        assert_eq!(fs::read_to_string(&image).unwrap(), EMBEDDED_IMAGE);
        assert!(
            fs::read_to_string(&image)
                .unwrap()
                .contains("IGNORE_PATTERNS")
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let again = materialize_embedded_sidecar(&cache).expect("reuse materialized sidecar");
        assert_eq!(again, path);
    }

    #[test]
    fn concurrent_materialize_does_not_share_a_temp_path() {
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("cache");
        let workers = (0..8)
            .map(|_| {
                let cache = cache.clone();
                std::thread::spawn(move || materialize_embedded_sidecar(&cache))
            })
            .collect::<Vec<_>>();
        let mut paths = Vec::new();
        for worker in workers {
            paths.push(worker.join().expect("thread").expect("materialize sidecar"));
        }
        let first = &paths[0];
        for path in &paths {
            assert_eq!(path, first);
            assert_eq!(fs::read_to_string(path).unwrap(), EMBEDDED_SIDECAR);
        }
        let leftovers = fs::read_dir(&cache)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftovers, 0);
    }
}
