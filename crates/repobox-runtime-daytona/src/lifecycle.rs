//! Daytona's lifecycle vocabulary: the intervals handed to `create`, the 23→6
//! state collapse, the supervisor axis and typed absence.
//!
//! Every constant and table here has exactly one home. The intervals in
//! particular: a second copy in the sidecar would let the two disagree about
//! whether a sandbox auto-deletes, and the one that wins would be the one
//! nobody read.

use repobox_core::RepoboxError;
use repobox_core::stack_errors::StackErrorCode;

/// Wall-clock TTL in minutes; `0` disables it.
///
/// A TTL kills a long-lived sandbox mid-life, and this design keeps one sandbox
/// per worktree for weeks. The parameter exists, so disabling it is a choice
/// rather than a workaround.
pub const TTL_MINUTES: i64 = 0;
/// Idle minutes before the control plane stops the sandbox.
///
/// Auto-stop fires **even with internal processes running**, so a longer idle
/// window buys no safety — only billing. The protection that matters is the
/// explicit `refresh_activity` keepalive.
pub const AUTO_STOP_MINUTES: i64 = 60;
/// Minutes stopped before the sandbox is archived (7 days).
///
/// Non-destructive, and an archived sandbox is not billed at all. Archived →
/// Deleted is a direct transition, so the reaper never restores in order to
/// delete.
pub const AUTO_ARCHIVE_MINUTES: i64 = 10_080;
/// Auto-delete, disabled with `-1`.
///
/// Deletion is a user decision. The cost is that `stack prune` becomes the sole
/// deletion authority, which is why the prune floor is not optional garnish.
pub const AUTO_DELETE_MINUTES: i64 = -1;
/// `ephemeral` forces `auto_delete_interval = 0` — delete on stop — which would
/// destroy the synced worktree on the first idle stop.
pub const EPHEMERAL: bool = false;

/// The ports whose standard preview hostname is recorded at create.
///
/// 8080 is the nginx gateway, 9000 the `MinIO` presign endpoint. Read from
/// `get_preview_link`, never composed from the sandbox id.
pub const STANDARD_PORTS: [u16; 2] = [8080, 9000];

/// The `intervals` object every `create` request carries.
///
/// One constructor, so the four values reach the sidecar from the constants
/// above and from nowhere else.
pub fn create_intervals() -> serde_json::Value {
    serde_json::json!({
        "ttl_minutes": TTL_MINUTES,
        "auto_stop_interval": AUTO_STOP_MINUTES,
        "auto_archive_interval": AUTO_ARCHIVE_MINUTES,
        "auto_delete_interval": AUTO_DELETE_MINUTES,
    })
}

/// Daytona's 23 sandbox states, collapsed to the six `stack status` reports.
///
/// There is no `Paused` arm. Pause is unreachable for container sandboxes, and
/// an arm that cannot run in production is an invitation to test a fiction —
/// including the "a resumed sandbox keeps its preview token" escape hatch,
/// which therefore does not exist for us: **every** restart rotates it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxPhase {
    /// A 404, or a fully drained listing that does not contain the id.
    Absent,
    Creating,
    Running,
    Stopped,
    Archived,
    Failed,
}

impl SandboxPhase {
    /// The wire token this phase is spelled with, in a record and in an event.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Creating => "creating",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Archived => "archived",
            Self::Failed => "failed",
        }
    }

    /// Parse the `repobox_state` a sidecar verb reported.
    ///
    /// `None` for anything else, and a caller must then treat the observation
    /// as unmade: inventing a phase for an unrecognised token is how a record
    /// gets deleted for a sandbox that is still running.
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "absent" => Some(Self::Absent),
            "creating" => Some(Self::Creating),
            "running" => Some(Self::Running),
            "stopped" => Some(Self::Stopped),
            "archived" => Some(Self::Archived),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    /// Whether `stack up` resumes this phase rather than creating.
    ///
    /// A stopped or archived sandbox keeps its filesystem *and* its preview
    /// hostnames, so resuming it is both cheaper and the only way to keep the
    /// hostname the frontend bundle was built against.
    pub fn is_resumable(self) -> bool {
        matches!(self, Self::Stopped | Self::Archived)
    }
}

/// Whether the supervisor repobox started inside the sandbox is still alive.
///
/// A second axis, because the sandbox being `started` says nothing about the
/// stack inside it: nginx is `exec`'d last by the supervisor, so a failure at
/// any earlier step leaves `:8080` answering 502 for as long as the sandbox
/// lives while the control plane reports perfect health. PR5 only carries the
/// shape; PR7's readiness gate is what consumes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SupervisorStatus {
    /// No session command recorded: the boot has not reached supervisor start.
    NotStarted,
    Running,
    Exited {
        exit_code: Option<i64>,
    },
    /// The exit code could not be read. Never folded into `Exited` — reporting
    /// a failure to read as a clean exit would abandon a healthy boot.
    Unknown,
}

impl SupervisorStatus {
    /// Read the `supervisor` object a `poll` response carries.
    pub fn from_poll(value: Option<&serde_json::Value>) -> Self {
        let Some(status) = value
            .and_then(|value| value.get("status"))
            .and_then(serde_json::Value::as_str)
        else {
            return Self::Unknown;
        };
        match status {
            "not_started" => Self::NotStarted,
            "running" => Self::Running,
            "exited" => Self::Exited {
                exit_code: value
                    .and_then(|value| value.get("exit_code"))
                    .and_then(serde_json::Value::as_i64),
            },
            _ => Self::Unknown,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::Running => "running",
            Self::Exited { .. } => "exited",
            Self::Unknown => "unknown",
        }
    }
}

/// Whether a sidecar failure proves the sandbox is gone.
///
/// Typed, not string-matched. `modal_sidecar.py`'s `ABSENT_MARKERS` substring
/// table does not port — Daytona raises `DaytonaNotFoundError` and carries a
/// status code, so the sidecar classifies at the source and reports
/// `kind: "sandbox_absent"`, which the shared transport turns into this one
/// code. The invariant the substring table protected is unchanged and is now
/// enforced by a type: the delete verb and the recovery ladder must never
/// disagree about what counts as gone, because one of them concluding "gone"
/// where the other concludes "unknown" is how a live sandbox loses the record
/// that is its only handle.
pub fn looks_absent(error: &RepoboxError) -> bool {
    error.code == StackErrorCode::HostedSandboxAbsent.code()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The six phases round-trip, and a token this build does not know is not
    /// quietly promoted into one that deletes records.
    #[test]
    fn every_phase_round_trips_and_an_unknown_token_is_none() {
        for phase in [
            SandboxPhase::Absent,
            SandboxPhase::Creating,
            SandboxPhase::Running,
            SandboxPhase::Stopped,
            SandboxPhase::Archived,
            SandboxPhase::Failed,
        ] {
            assert_eq!(SandboxPhase::from_token(phase.as_str()), Some(phase));
        }
        assert_eq!(SandboxPhase::from_token("paused"), None);
        assert_eq!(SandboxPhase::from_token(""), None);
    }

    #[test]
    fn only_a_stopped_or_archived_sandbox_is_resumed() {
        assert!(SandboxPhase::Stopped.is_resumable());
        assert!(SandboxPhase::Archived.is_resumable());
        for phase in [
            SandboxPhase::Absent,
            SandboxPhase::Creating,
            SandboxPhase::Running,
            SandboxPhase::Failed,
        ] {
            assert!(!phase.is_resumable());
        }
    }

    /// An absent or malformed supervisor object is `Unknown`, and a
    /// non-`None` exit code is the only thing that reads as `Exited`.
    #[test]
    fn an_unreadable_supervisor_status_is_unknown_and_never_an_exit() {
        assert_eq!(
            SupervisorStatus::from_poll(Some(&serde_json::json!({"status": "running"}))),
            SupervisorStatus::Running
        );
        assert_eq!(
            SupervisorStatus::from_poll(Some(
                &serde_json::json!({"status": "exited", "exit_code": 1})
            )),
            SupervisorStatus::Exited { exit_code: Some(1) }
        );
        assert_eq!(
            SupervisorStatus::from_poll(Some(&serde_json::json!({"status": "not_started"}))),
            SupervisorStatus::NotStarted
        );
        for malformed in [
            serde_json::json!({}),
            serde_json::json!({"status": "who-knows"}),
            serde_json::json!({"status": null}),
        ] {
            assert_eq!(
                SupervisorStatus::from_poll(Some(&malformed)),
                SupervisorStatus::Unknown,
                "{malformed} must not become a verdict"
            );
        }
        assert_eq!(
            SupervisorStatus::from_poll(None),
            SupervisorStatus::Unknown,
            "a poll that reported no supervisor axis has not observed one"
        );
    }

    /// The four intervals reach the sidecar from the constants and nowhere
    /// else, and `ephemeral` stays false: it would force delete-on-stop and
    /// destroy the synced worktree on the first idle stop.
    #[test]
    fn the_create_intervals_are_the_documented_settings() {
        assert_eq!(
            create_intervals(),
            serde_json::json!({
                "ttl_minutes": 0,
                "auto_stop_interval": 60,
                "auto_archive_interval": 10_080,
                "auto_delete_interval": -1,
            })
        );
        const { assert!(!EPHEMERAL) };
    }

    #[test]
    fn absence_is_the_typed_code_and_not_a_message_substring() {
        assert!(looks_absent(
            &StackErrorCode::HostedSandboxAbsent.error("sandbox sb-1 is gone")
        ));
        assert!(!looks_absent(
            &StackErrorCode::HostedSidecarFailed.error("poll failed: not found in the listing")
        ));
    }
}
