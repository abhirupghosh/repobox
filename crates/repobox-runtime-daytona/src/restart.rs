//! Hosted Daytona `stack restart`: make a synced edit visible without a
//! teardown.
//!
//! A sandbox serves a production Next build through `next start` and runs
//! `uvicorn` without `--reload`. `stack sync` therefore delivers bytes that
//! change nothing the sandbox is serving, and before this the only way to see
//! a one-line edit was `stack down` then `stack up` — 85 seconds, and it threw
//! away the warm database, the restored clone and every other service to pick
//! up that one line (repobox#300).
//!
//! Modal cannot do this and the refusal there stands: a Modal sandbox's
//! entrypoint *is* the sandbox, so "restart" could only mean terminate and
//! create (ADR 0001 deviation A9). Daytona's supervisor is a session command
//! against a filesystem that outlives it, which is precisely the difference
//! that makes an in-place restart real here.
//!
//! **This drives the sidecar's `exec` verb rather than a `restart` verb of its
//! own.** A restart is one argv in one session with one exit code — the exact
//! shape `exec` already implements, guards (workdir, truncation, returncode)
//! included — and a second Python verb would be the same ninety lines with a
//! different name, diverging the first time one of them was fixed. What is
//! restart-specific is the argv, the reason parsed out of the stream, and the
//! error code, and all three live here.

use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;
use repobox_runtime_hosted::ready::ReadyLeg;
use repobox_runtime_hosted::record::HostedRecord;
use repobox_runtime_hosted::sidecar::StreamSink;

use crate::DaytonaRuntime;
use crate::exec::HOSTED_EXEC_WORKDIR;

/// The supervisor's restart entrypoint, at its absolute path in the sandbox.
///
/// Absolute rather than relative to [`HOSTED_EXEC_WORKDIR`] so the command
/// reads the same in a log, an error message and this file.
pub const HOSTED_RESTART_SCRIPT: &str = "/workspace/platform/scripts/modal_neura_restart.sh";

/// The machine-readable cause a failed restart prints on its own line.
const REASON_PREFIX: &str = "reason=";

/// Which service a restart brings back.
///
/// A closed vocabulary, and the same four words the supervisor's script takes,
/// because a token this crate invented would have to be translated somewhere
/// and the translation is the thing that rots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RestartTarget {
    /// `bun run build`, then `next start`.
    Frontend,
    /// `uvicorn sandbox_entry:app`.
    Api,
    /// `neura-temporal-worker`.
    Worker,
    /// All three, api first.
    All,
}

impl RestartTarget {
    /// Every token a caller may type, in help-text order.
    pub const TOKENS: &'static [&'static str] = &["frontend", "api", "worker", "all"];

    /// Resolve a caller's token, accepting the aliases `stack logs` already
    /// answers to.
    ///
    /// `web` and `temporal-worker` are the names `stack status` and
    /// `stack logs` print, so an agent that read one of those and typed it
    /// back gets a restart rather than a spelling lecture. The canonical
    /// tokens remain the four the script takes.
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "frontend" | "web" => Some(Self::Frontend),
            "api" => Some(Self::Api),
            "worker" | "temporal-worker" => Some(Self::Worker),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// The argument the supervisor's script takes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Frontend => "frontend",
            Self::Api => "api",
            Self::Worker => "worker",
            Self::All => "all",
        }
    }

    /// The readiness legs this restart can have invalidated.
    ///
    /// The frontend's leg is `/sign-in` and it is the load-bearing one: release
    /// admission short-circuits that route, so a sandbox whose rebuild produced
    /// a stamp mismatch answers 200 on `/api-health` and 503 on `/sign-in`
    /// forever. The gateway leg rides along with it because nginx is what
    /// proxies both.
    ///
    /// The worker deliberately has **none**. It binds no port and exposes no
    /// health endpoint; its only observable is `repobox stack logs worker`, and
    /// inventing a probe would be asserting something this runtime cannot see.
    pub const fn legs(self) -> &'static [ReadyLeg] {
        match self {
            // `all` and `frontend` share a set, and deliberately: `all`
            // restarts the worker too, and the worker contributes no leg, so
            // the union is exactly the frontend's pair.
            Self::Frontend | Self::All => &[ReadyLeg::Gateway, ReadyLeg::Frontend],
            Self::Api => &[ReadyLeg::Gateway],
            Self::Worker => &[],
        }
    }

    /// Which services a synced repository can have invalidated.
    ///
    /// The frontend root feeds only the frontend. The checkout and the harness
    /// worktree both feed the Python environment the api and the worker share,
    /// so either one invalidates both — the worker imports the same modules the
    /// api does, and restarting one of the pair would leave the sandbox serving
    /// two different revisions of the same code.
    pub fn for_synced_repo(repo: &str) -> &'static [Self] {
        match repo {
            crate::sync::FRONTEND_NAME => &[Self::Frontend],
            crate::sync::CHECKOUT_NAME | crate::sync::HARNESS_NAME => &[Self::Api, Self::Worker],
            _ => &[],
        }
    }
}

impl std::fmt::Display for RestartTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What one restart did.
#[derive(Clone, Debug)]
pub struct HostedRestart {
    /// The service that was restarted.
    pub target: RestartTarget,
    /// How long the whole script took, as the host measured it.
    pub elapsed_ms: u64,
}

impl DaytonaRuntime {
    /// Run the supervisor's restart script for one service and stream its
    /// output.
    ///
    /// The script's own stdout is the progress report — it names each phase and
    /// prints the tail of the failing log — so this forwards every line to
    /// `sink` as it arrives rather than buffering a summary. A non-zero exit is
    /// [`StackErrorCode::HostedRestartFailed`], carrying the `reason=` token
    /// the script printed so the caller reports a cause rather than
    /// pattern-matching English.
    pub async fn restart_in_sandbox(
        &self,
        record: &HostedRecord,
        sandbox_id: &str,
        target: RestartTarget,
        sink: StreamSink<'_>,
    ) -> Result<HostedRestart> {
        let argv = restart_argv(target);
        let started = std::time::Instant::now();
        // The reason is read off the stream rather than out of a second call:
        // the script prints it once, immediately before it exits, and the exit
        // code alone says only that something failed.
        let mut reason: Option<String> = None;
        let mut tee = |stream: &str, line: &str| {
            if let Some(found) = reason_in_line(line) {
                reason = Some(found.to_owned());
            }
            sink(stream, line);
        };
        let exec = self
            .exec_in_sandbox(record, sandbox_id, &argv, &mut tee)
            .await?;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if exec.returncode != 0 {
            return Err(StackErrorCode::HostedRestartFailed.exec_error(format!(
                "restarting `{target}` in the Daytona sandbox failed with exit {code}{reason}; the sandbox and every other service are still running",
                code = exec.returncode,
                reason = reason.as_deref().map_or_else(
                    // Not a guess at a cause: an exit code without a reason
                    // means the script died before it could name one, and the
                    // streamed output above is where that shows.
                    || " and named no reason".to_owned(),
                    |reason| format!(" (reason={reason})"),
                ),
            )));
        }
        Ok(HostedRestart { target, elapsed_ms })
    }
}

/// The argv a restart runs in [`HOSTED_EXEC_WORKDIR`].
///
/// `bash` explicitly rather than relying on the script's executable bit: the
/// checkout arrives through a git bundle apply, and a mode bit is one more
/// thing that can be wrong about a file that is otherwise correct.
pub fn restart_argv(target: RestartTarget) -> Vec<String> {
    debug_assert!(HOSTED_RESTART_SCRIPT.starts_with(HOSTED_EXEC_WORKDIR));
    vec![
        "bash".to_owned(),
        HOSTED_RESTART_SCRIPT.to_owned(),
        target.as_str().to_owned(),
    ]
}

/// The `reason=` token a restart line carries, if it carries one.
///
/// Anchored on the last occurrence so a line that quotes the convention while
/// explaining it cannot shadow the line that states it.
fn reason_in_line(line: &str) -> Option<&str> {
    let start = line.rfind(REASON_PREFIX)? + REASON_PREFIX.len();
    let token = line[start..]
        .split_whitespace()
        .next()
        .filter(|token| !token.is_empty())?;
    Some(token)
}

#[cfg(test)]
mod tests {
    use super::{HOSTED_RESTART_SCRIPT, RestartTarget, reason_in_line, restart_argv};
    use repobox_runtime_hosted::ready::ReadyLeg;

    #[test]
    fn every_token_round_trips_and_the_aliases_resolve() {
        for token in RestartTarget::TOKENS {
            let target = RestartTarget::from_token(token).expect("a listed token resolves");
            assert_eq!(
                target.as_str(),
                *token,
                "the token is the script's argument"
            );
        }
        assert_eq!(
            RestartTarget::from_token("web"),
            Some(RestartTarget::Frontend),
            "`web` is the name `stack status` prints"
        );
        assert_eq!(
            RestartTarget::from_token("temporal-worker"),
            Some(RestartTarget::Worker),
            "`temporal-worker` is the name `stack logs` prints"
        );
        assert_eq!(RestartTarget::from_token("everything"), None);
        assert_eq!(RestartTarget::from_token(""), None);
    }

    #[test]
    fn the_argv_names_the_scripts_absolute_path_and_one_service() {
        assert_eq!(
            restart_argv(RestartTarget::Frontend),
            vec![
                "bash".to_owned(),
                HOSTED_RESTART_SCRIPT.to_owned(),
                "frontend".to_owned()
            ]
        );
    }

    #[test]
    fn a_synced_repo_invalidates_the_services_it_feeds() {
        assert_eq!(
            RestartTarget::for_synced_repo("neura-frontend"),
            &[RestartTarget::Frontend]
        );
        // Both, never one: the worker imports the modules the api does, and
        // restarting half the pair leaves two revisions of the same code live.
        assert_eq!(
            RestartTarget::for_synced_repo("platform"),
            &[RestartTarget::Api, RestartTarget::Worker]
        );
        assert_eq!(
            RestartTarget::for_synced_repo("neura-harness"),
            &[RestartTarget::Api, RestartTarget::Worker]
        );
        assert!(RestartTarget::for_synced_repo("something-else").is_empty());
    }

    #[test]
    fn the_worker_claims_no_readiness_leg() {
        assert!(
            RestartTarget::Worker.legs().is_empty(),
            "the worker binds no port; a probe here would assert what this runtime cannot see"
        );
        assert!(RestartTarget::Frontend.legs().contains(&ReadyLeg::Frontend));
        assert_eq!(RestartTarget::Api.legs(), &[ReadyLeg::Gateway]);
    }

    #[test]
    fn the_reason_is_read_off_the_line_the_script_prints() {
        assert_eq!(
            reason_in_line("[restart] reason=restart_frontend_build_failed"),
            Some("restart_frontend_build_failed")
        );
        assert_eq!(reason_in_line("[restart] frontend: build complete"), None);
        // A line that merely mentions the convention must not shadow a real
        // one, and a trailing `reason=` with nothing after it is not a reason.
        assert_eq!(reason_in_line("every failure prints reason="), None);
    }
}
