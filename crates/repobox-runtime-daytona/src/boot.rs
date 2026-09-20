//! Starting the certified supervisor in a session this launch owns.
//!
//! The single structural difference between this runtime and Modal's. On Modal
//! the supervisor **is** the sandbox entrypoint: its death and the sandbox's
//! are one event, and `start.sh` had to poll `/tmp/public-url` for a hostname
//! that did not exist when it started. Here the sandbox comes up from a
//! snapshot first, its preview hostnames are derivable before anything boots,
//! and the supervisor is an async command in a named session — which is what
//! gives the readiness gate a supervisor axis to interleave, instead of a
//! 45-minute wait on a `:8080` that nginx will never bind.
//!
//! **The environment travels in a file, not in argv.** `SessionExecuteRequest`
//! has exactly one caller-settable field, `command`, and no `env` anywhere in
//! the toolbox wire models, so an `env NAME=value` prefix would write every
//! `WorkOS` key into a command string the toolbox stores and `get_session_command`
//! reads back. The sandbox's create-time `env_vars` map is the other candidate
//! and it covers only half the cases: it is create-time **only**, with no SDK
//! call to change it, so a RESUMED sandbox — the advertised second `stack up` —
//! would boot with whatever the create injected weeks ago. A 0600 file in a
//! 0700 directory, sourced and deleted inside the same command, covers both
//! paths with one mechanism.

use std::path::Path;
use std::time::Duration;

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

use crate::sidecar;

/// Where the synced platform checkout's supervisor lands inside the sandbox.
pub const SUPERVISOR_SCRIPT: &str = "/workspace/platform/scripts/modal_neura_start.sh";
/// The directory the supervisor runs from.
pub const SUPERVISOR_WORKDIR: &str = "/workspace/platform";
/// Where a staged harness checkout's SDK lands, for `NEURA_HARNESS_SDK_PATH`.
pub const HARNESS_SDK_PATH: &str = "/workspace/neura-harness/packages/sdk";

/// The host's deadline for the start call itself.
///
/// It covers a directory create, one small upload and two toolbox round trips
/// — never the boot, which is asynchronous by construction and is what the
/// readiness gate's budget is for.
pub const START_TIMEOUT_SECONDS: u64 = 300;

/// The session id for one launch's supervisor.
///
/// Named for the launch rather than randomly, so a `stack status` that has only
/// the record can still find the session, and so two launches against the same
/// sandbox cannot collide on one id.
pub fn boot_session_id(launch_id: &str) -> String {
    format!("repobox-boot-{launch_id}")
}

/// What `supervisor_start` proved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SupervisorStarted {
    pub session_id: String,
    pub command_id: String,
    /// Names only, and only ever names. The values are the reason the verb
    /// stages a file instead of composing a command string.
    pub env_var_names: Vec<String>,
}

impl SupervisorStarted {
    /// The `hosted_supervisor_started` payload.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "session_id": self.session_id,
            "command_id": self.command_id,
            "env_var_names": self.env_var_names,
            "env_var_count": self.env_var_names.len(),
            "script": SUPERVISOR_SCRIPT,
            "workdir": SUPERVISOR_WORKDIR,
        })
    }
}

/// Start the supervisor, handing the sidecar the 0600 bundle it stages.
///
/// `secret_file` is not optional in practice and the sidecar refuses an empty
/// environment: a supervisor booted without it would come up with no `WorkOS`
/// credentials, no public URL and `MinIO`'s default password on a published
/// port, and would then fail the readiness gate forty minutes later for
/// reasons the gate cannot name.
pub async fn supervisor_start(
    sandbox_id: &str,
    session_id: &str,
    secret_file: Option<&Path>,
) -> Result<SupervisorStarted> {
    let response = sidecar::invoke_with_secret_file_within(
        "supervisor_start",
        &serde_json::json!({
            "sandbox_id": sandbox_id,
            "session_id": session_id,
            "script": SUPERVISOR_SCRIPT,
            "workdir": SUPERVISOR_WORKDIR,
        }),
        secret_file,
        Duration::from_secs(START_TIMEOUT_SECONDS),
    )
    .await?;
    interpret(&response)
}

fn interpret(response: &serde_json::Value) -> Result<SupervisorStarted> {
    let data = sidecar::payload(response);
    let text = |key: &str| {
        data.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    // Both ids or neither. A started supervisor nothing can observe is the
    // failure mode the session exists to remove, so accepting a half-answer
    // here would hand the readiness gate a corpse it cannot recognise.
    let (Some(session_id), Some(command_id)) = (text("session_id"), text("command_id")) else {
        return Err(StackErrorCode::HostedSidecarFailed.error(
            "the Daytona sidecar reported the supervisor as started without both a session id and a command id; without the pair the readiness gate has no supervisor axis and would wait out its whole budget on a stack that may already be dead",
        ));
    };
    Ok(SupervisorStarted {
        session_id,
        command_id,
        env_var_names: data
            .get("env_var_names")
            .and_then(serde_json::Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::{boot_session_id, interpret};

    #[test]
    fn a_boot_session_is_named_for_its_launch() {
        assert_eq!(
            boot_session_id("0193f0a2-1111-2222-3333-444455556666"),
            "repobox-boot-0193f0a2-1111-2222-3333-444455556666"
        );
    }

    #[test]
    fn a_start_without_both_ids_is_refused_rather_than_half_recorded() {
        let full = serde_json::json!({"data": {
            "session_id": "repobox-boot-abc",
            "command_id": "cmd-1",
            "env_var_names": ["SANDBOX_PUBLIC_URL", "WORKOS_API_KEY"],
        }});
        let started = interpret(&full).expect("a complete answer");
        assert_eq!(started.command_id, "cmd-1");
        assert_eq!(started.env_var_names.len(), 2);
        // Names only: the event must be safe to print and to write to a record.
        assert!(!started.to_json().to_string().contains("sk-"));

        for missing in ["session_id", "command_id"] {
            let mut partial = full.clone();
            partial["data"][missing] = serde_json::Value::String(String::new());
            let error = interpret(&partial).expect_err("a half answer");
            assert_eq!(error.code, "hosted_sidecar_failed");
            assert!(error.message.contains("supervisor axis"));
        }
    }
}
