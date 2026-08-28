use std::path::{Path, PathBuf};
use std::process::Stdio;

use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const SIDECAR_PATH_ENV: &str = "REPOBOX_MODAL_SIDECAR";
pub const TTL_SECONDS: u64 = 21_600;
pub const IDLE_TIMEOUT_SECONDS: u64 = 7_200;

pub async fn invoke(verb: &str, request: &serde_json::Value) -> Result<serde_json::Value> {
    let payload = serde_json::to_vec(request).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_sidecar_encode_failed",
            error.to_string(),
        )
    })?;
    let mut command = sidecar_command(verb)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
        stdin.write_all(&payload).await?;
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
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("python/modal_sidecar.py");
    if !script.is_file() {
        return Err(StackErrorCode::HostedSdkUnavailable.error(format!(
            "hosted Modal sidecar `{}` is missing",
            script.display()
        )));
    }
    let mut command = Command::new("uv");
    command
        .args(["run", "--with", "modal", "--python", "3.12"])
        .arg(script)
        .arg(verb);
    Ok(command)
}
