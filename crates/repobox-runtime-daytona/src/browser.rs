//! Browser sessions live in their own persistent Daytona process session.

use std::path::Path;
use std::time::Duration;

use repobox_core::{ErrorKind, RepoboxError, Result};
use serde_json::{Value, json};

use crate::sidecar;

/// Explicitly install pinned browser dependencies into an existing sandbox.
pub async fn setup(sandbox: &str) -> Result<Value> {
    invoke(
        "browser_setup",
        &json!({"sandbox_id": sandbox}),
        Duration::from_mins(16),
    )
    .await
}

/// Start a browser in an existing, running sandbox. No sandbox is provisioned.
pub async fn open(sandbox: &str, session: &str, preset: &str) -> Result<Value> {
    invoke(
        "browser_open",
        &json!({"sandbox_id": sandbox, "session_id": session, "preset": preset}),
        Duration::from_mins(3),
    )
    .await
}

/// Send a bounded request to the session's private browser worker.
pub async fn request(sandbox: &str, session: &str, request: &Value) -> Result<Value> {
    invoke(
        "browser_request",
        &json!({"sandbox_id": sandbox, "session_id": session, "request": request}),
        Duration::from_secs(210),
    )
    .await
}

/// Download and verify one artifact from an owned run to a new local file.
pub async fn fetch(
    sandbox: &str,
    session: &str,
    run: &str,
    filename: &str,
    destination: &Path,
) -> Result<Value> {
    invoke(
        "browser_fetch",
        &json!({
            "sandbox_id": sandbox,
            "session_id": session,
            "run_id": run,
            "filename": filename,
            "destination": destination,
        }),
        Duration::from_mins(8),
    )
    .await
}

/// Close an idle browser and delete its remote session. Active capture is refused.
pub async fn close(sandbox: &str, session: &str) -> Result<Value> {
    invoke(
        "browser_close",
        &json!({"sandbox_id": sandbox, "session_id": session}),
        Duration::from_secs(210),
    )
    .await
}

async fn invoke(verb: &str, request: &Value, deadline: Duration) -> Result<Value> {
    if std::env::var(sidecar::API_KEY_ENV)
        .ok()
        .is_none_or(|key| key.trim().is_empty())
    {
        return Err(
            repobox_core::stack_errors::StackErrorCode::DaytonaApiKeyMissing
                .error("DAYTONA_API_KEY must be present to control the recorded Daytona browser"),
        );
    }
    interpret(&sidecar::invoke_within(verb, request, deadline).await?)
}

fn interpret(response: &Value) -> Result<Value> {
    let data = sidecar::payload(response);
    if let Some(error) = data.get("browser_error") {
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| code.starts_with("browser_"))
            .unwrap_or("browser_transport_failed");
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("The browser operation failed.");
        let kind = if code.starts_with("browser_invalid_") || code == "browser_request_too_large" {
            ErrorKind::Usage
        } else if matches!(
            code,
            "browser_session_exists"
                | "browser_recording_active"
                | "browser_already_recording"
                | "browser_setup_active_session"
                | "browser_setup_busy"
        ) {
            ErrorKind::Conflict
        } else if matches!(code, "browser_session_not_found" | "browser_sandbox_absent") {
            ErrorKind::NotFound
        } else {
            ErrorKind::Runtime
        };
        let suggestion = if code.starts_with("browser_setup_")
            || code == "browser_dependencies_missing"
        {
            "Resolve the reported dependency issue, then run `repobox browser setup -e ENV` for this sandbox; setup preserves existing profiles and evidence."
        } else {
            "Inspect the browser session before retrying; a lost action response does not prove the action was not executed."
        };
        return Err(RepoboxError::new(kind, code, message).with_suggestion(suggestion));
    }
    if !data.is_object() {
        return Err(RepoboxError::new(
            ErrorKind::Runtime,
            "browser_protocol_invalid",
            "The browser transport returned no structured result.",
        ));
    }
    Ok(data.clone())
}

#[cfg(test)]
mod tests {
    use super::interpret;
    use repobox_core::ErrorKind;
    use serde_json::json;

    #[test]
    fn worker_errors_remain_actionable_errors() {
        let error = interpret(&json!({"ok":true,"data":{"browser_error":{
            "code":"browser_session_exists","message":"Session is already owned"
        }}}))
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert_eq!(error.code, "browser_session_exists");
        assert!(!error.suggestion.unwrap().contains("stack down"));
    }

    #[test]
    fn returns_data_without_sidecar_framing() {
        assert_eq!(
            interpret(&json!({"ok":true,"event":"result","data":{"status":"ready"}})).unwrap(),
            json!({"status":"ready"}),
        );
        assert!(interpret(&json!({"data":null})).is_err());
    }
}
