//! Provider-neutral sidecar transport for the hosted runtimes.
//!
//! Every hosted runtime drives a Python SDK through `uv run --with <package>`
//! and a JSON-in / JSONL-out sidecar script. The package name, the script, the
//! override variables and the verb set differ per provider and are carried by
//! [`SidecarSpec`]; the process supervision, the deadline arithmetic, the
//! cancel semantics and the line bounds do not, and live here.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use repobox_core::stack_errors::StackErrorCode;
use repobox_core::{ErrorKind, RepoboxError, Result};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::redact::{redact_secret_values, with_stderr_tail};
use crate::secrets::SECRET_FILE_ENV;

/// What one provider's sidecar differs in.
///
/// Every field is a name or a path this transport would otherwise hard-code.
/// They are spelled out rather than derived so a second provider cannot
/// silently move an existing provider's cache directory or override variable
/// by changing a formatting rule.
#[derive(Clone, Copy, Debug)]
pub struct SidecarSpec {
    /// How the provider is named in operator-facing failures ("Modal").
    pub label: &'static str,
    /// Override naming a prebuilt sidecar executable, bypassing `uv`.
    pub path_env: &'static str,
    /// Operator override for the host-side deadline, in whole seconds.
    pub timeout_env: &'static str,
    /// Operator override for the *remote* command's budget, in whole seconds.
    pub exec_timeout_env: &'static str,
    /// The Python distribution `uv run --with` resolves.
    pub package: &'static str,
    /// The interpreter `uv run --python` pins.
    pub python_version: &'static str,
    /// The sidecar script's file name (`modal_sidecar.py`).
    pub script_file_name: &'static str,
    /// That file name without its extension, used for cache file names.
    pub script_stem: &'static str,
    /// The provider crate's `python/` directory, preferred when it exists.
    pub source_python_dir: &'static str,
    /// Leaf of the embedded-script cache directory (`modal-sidecar`).
    pub cache_dir_name: &'static str,
    /// The script embedded in the binary, for a packaged install.
    pub embedded_script: &'static str,
    /// Further files the embedded script imports, written beside it.
    pub embedded_extras: &'static [(&'static str, &'static str)],
}

/// ADR 0001 §5 budgets 45 minutes for a cold image bake plus tunnel allocation.
pub const CREATE_TIMEOUT_SECONDS: u64 = 2_700;
/// `reserve` and `terminate` are control-plane calls; they never bake an image.
pub const CONTROL_TIMEOUT_SECONDS: u64 = 300;
/// A hosted `stack exec` runs a caller-supplied command — a test suite, a
/// migration — so neither the control-plane budget nor the cold-bake budget
/// describes it, and it gets its own override, named per provider by
/// [`SidecarSpec::exec_timeout_env`].
pub const EXEC_TIMEOUT_SECONDS: u64 = 3_600;
/// The *remote* process carries the exec budget itself
/// (`Sandbox.exec(timeout=…)`), which bounds how long a command can keep
/// running in a billed sandbox after this host kills the sidecar — killing the
/// sidecar does not itself cancel `sandbox.exec`. The host's own deadline is that budget
/// plus a grace window, so the remote side times out first and the sidecar
/// still reports a structured failure instead of dying to a `SIGKILL` that
/// says nothing. The grace never exceeds the budget, so a deliberately tiny
/// budget stays tiny.
pub const EXEC_DEADLINE_GRACE_SECONDS: u64 = 30;
/// A caller's own command is not a control-plane call: if these ever converge,
/// a hosted `stack exec` starts being killed on the control budget.
const _: () = assert!(EXEC_TIMEOUT_SECONDS > CONTROL_TIMEOUT_SECONDS);
/// Ceiling on the liveness poll a **read** surface makes.
///
/// `stack status` is a bounded read: before liveness it cost one HTTP probe
/// with a 10s request timeout and nothing else. A control-plane poll under the
/// ordinary 300s control deadline would let a hung sidecar — or a cold `uv`
/// cache resolving `--with modal` — hold a status call for five minutes. The
/// poll is allowed to fail: an unanswered poll is `Liveness::Unknown`, which is
/// the honest answer, so a short ceiling costs a verdict rather than the truth.
pub const STATUS_LIVENESS_TIMEOUT_SECONDS: u64 = 15;
/// How much of a streaming verb's stderr is retained for an error envelope.
/// The tail is bounded again by [`redact_sidecar_stderr`]; this only stops an
/// unbounded read.
const STREAMED_STDERR_CAPTURE_BYTES: u64 = 64 * 1024;
/// Bound on one raw stdout line read from the sidecar, in bytes.
///
/// The sidecar bounds each line it emits to `SIDECAR_STREAM_LINE_CHARS`
/// characters; this is that line's JSON encoding with room for every character
/// to have escaped, so the sandbox's own bound binds first and this one only
/// catches a sidecar that ignored it. Both exist: a bound only on what is
/// *emitted* leaves the host buffering whatever arrives, which is why this one
/// guards every streaming verb rather than only the one whose sidecar caps.
pub const SIDECAR_LINE_BYTES: usize = 256 * 1024;
/// The sidecar's per-line character bound (`modal_sidecar.py`
/// `STREAM_LINE_CHARS`). Wider than [`crate::redact::STREAM_LINE_MAX_CHARS`]
/// on purpose: the
/// host classifies a whole line for secrets before truncating it for display,
/// so the window the classifier sees has to be wider than the display bound.
pub const SIDECAR_STREAM_LINE_CHARS: usize = 20_000;
/// The classifier's window must be wider than the display bound, or
/// [`crate::redact::redact_streamed_log_line`] never sees a secret name the
/// display bound cut
/// off.
const _: () = assert!(SIDECAR_STREAM_LINE_CHARS > crate::redact::STREAM_LINE_MAX_CHARS);
/// A conforming sidecar's longest line must fit inside the raw byte cap even
/// when every one of its characters escapes to `\uXXXX`, or a legitimate line
/// gets cut and stops parsing as JSON.
const _: () = assert!(SIDECAR_LINE_BYTES > SIDECAR_STREAM_LINE_CHARS * 6 + 1_024);
/// Receives one already-redacted line of remote output as it arrives.
///
/// Deliberately infallible: a caller whose own write fails records that itself
/// and keeps draining, because abandoning the pipe mid-verb would leave the
/// sidecar — and the remote command behind it — running unattended.
pub type StreamSink<'a> = &'a mut (dyn FnMut(&str, &str) + Send);
pub async fn invoke(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
) -> Result<serde_json::Value> {
    invoke_within(spec, verb, request, sidecar_deadline(spec, verb)).await
}

/// [`invoke`] with an explicit deadline, for a caller that is cheaper than the
/// verb's default budget allows — see [`status_liveness_deadline`].
pub async fn invoke_within(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
    deadline: Duration,
) -> Result<serde_json::Value> {
    invoke_with_secret_file_within(spec, verb, request, None, deadline).await
}

pub async fn invoke_with_secret_file(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
) -> Result<serde_json::Value> {
    invoke_with_secret_file_within(
        spec,
        verb,
        request,
        secret_file,
        sidecar_deadline(spec, verb),
    )
    .await
}

pub async fn invoke_with_secret_file_within(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
    deadline: Duration,
) -> Result<serde_json::Value> {
    invoke_with_environment(spec, verb, request, secret_file, &BTreeMap::new(), deadline).await
}

/// [`invoke_with_secret_file_within`] plus names set in the **sidecar's own
/// process environment**.
///
/// One caller: `dump_fetch`, whose six `REPOBOX_R2_*` keys the sidecar reads
/// from `os.environ` because that is the one channel that cannot end up in a
/// request, a record or an event by accident. The host resolves them from the
/// vault and hands them over here.
///
/// Deliberately **not** a general escape hatch for passing secrets to a verb.
/// A value here reaches one short-lived child process and nothing else: it is
/// never written to the sandbox's `env_vars`, never persisted, and the shared
/// redactor already masks these names wherever a line could carry one.
pub async fn invoke_with_environment(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
    environment: &BTreeMap<String, String>,
    deadline: Duration,
) -> Result<serde_json::Value> {
    invoke_uncorrected(spec, verb, request, secret_file, environment, deadline)
        .await
        .map_err(|error| retarget_suggestion(error, verb))
}

async fn invoke_uncorrected(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
    secret_file: Option<&Path>,
    environment: &BTreeMap<String, String>,
    deadline: Duration,
) -> Result<serde_json::Value> {
    let payload = serde_json::to_vec(request).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_sidecar_encode_failed",
            error.to_string(),
        )
    })?;
    let mut command = sidecar_command(spec, verb)?;
    for (name, value) in child_environment(secret_file, environment) {
        command.env(name, value);
    }
    command
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let result = run_sidecar(spec, verb, command, &payload, deadline).await;
    if let Some(path) = secret_file {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Re-aim a sidecar failure's recovery guidance at the verb that raised it.
///
/// `exec` shares `hosted_sidecar_timeout`, `hosted_sidecar_failed`, and
/// `hosted_sdk_unavailable` with `create`, whose catalog suggestions tell an
/// agent to clear the record a failed launch left behind and retry the launch.
/// A failed `exec` leaves nothing behind — the sandbox it ran in is live and
/// still recorded — so that advice destroys a working stack and then loops into
/// `hosted_stack_active`. One choke point, so no error site can forget.
fn retarget_suggestion(error: RepoboxError, verb: &str) -> RepoboxError {
    if verb != "exec" {
        return error;
    }
    match StackErrorCode::from_code(&error.code).and_then(StackErrorCode::exec_suggestion) {
        Some(suggestion) => error.with_suggestion(suggestion),
        None => error,
    }
}

/// A positive whole-second override read from `name`, if there is one.
fn configured_seconds(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
}

/// The operator override, or `default` when it is absent, non-numeric, or zero.
fn configured_deadline_seconds(spec: &SidecarSpec, default: u64) -> u64 {
    configured_seconds(spec.timeout_env).unwrap_or(default)
}

/// The budget handed to the *remote* process for `exec`.
///
/// A caller's own command has nothing to do with a cold image bake, so it gets
/// its own override. On the shared variable alone, an operator who lowered it
/// to fail a hung launch fast silently capped every hosted test suite, and one
/// who raised it for a bake raised every caller's command with it. The shared
/// variable stays the fallback so an existing setting keeps working.
pub fn exec_remote_timeout_seconds(spec: &SidecarSpec) -> u64 {
    configured_seconds(spec.exec_timeout_env)
        .or_else(|| configured_seconds(spec.timeout_env))
        .unwrap_or(EXEC_TIMEOUT_SECONDS)
}

/// How long the sidecar may run before the child is killed and the call fails.
///
/// Two overrides, two concerns, and they compose rather than compete: the
/// shared `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS` bounds how long *this host*
/// waits on a sidecar process, while `exec` derives its host deadline from the
/// budget the **remote** command carries ([`exec_remote_timeout_seconds`]) so
/// the remote side always times out first. [`status_liveness_deadline`] is the
/// third case: a read surface takes the *minimum* of the control deadline and
/// its own ceiling, so an operator can tighten it but never unbound it.
pub fn sidecar_deadline(spec: &SidecarSpec, verb: &str) -> Duration {
    let seconds = match verb {
        "create" => configured_deadline_seconds(spec, CREATE_TIMEOUT_SECONDS),
        "exec" => {
            let budget = exec_remote_timeout_seconds(spec);
            budget.saturating_add(budget.min(EXEC_DEADLINE_GRACE_SECONDS))
        }
        _ => configured_deadline_seconds(spec, CONTROL_TIMEOUT_SECONDS),
    };
    Duration::from_secs(seconds)
}

/// The environment variable that actually governs `verb`'s deadline.
///
/// Named in the timeout message rather than assuming the shared one: `exec` has
/// its own budget, and pointing a caller at `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`
/// would have them raise the *launch* budget to make a test suite fit.
fn timeout_override_env(spec: &SidecarSpec, verb: &str) -> &'static str {
    if verb == "exec" {
        spec.exec_timeout_env
    } else {
        spec.timeout_env
    }
}

/// The bound a read surface's liveness poll runs under.
///
/// The minimum of the ordinary control deadline and
/// [`STATUS_LIVENESS_TIMEOUT_SECONDS`], so `REPOBOX_MODAL_SIDECAR_TIMEOUT_SECONDS`
/// can still make it *shorter* — an operator can tighten a read surface but
/// cannot accidentally unbound one by raising the launch budget.
pub fn status_liveness_deadline(spec: &SidecarSpec) -> Duration {
    sidecar_deadline(spec, "poll").min(Duration::from_secs(STATUS_LIVENESS_TIMEOUT_SECONDS))
}

/// A bounded, secret-redacted tail of the sidecar's stderr.
///
/// Two layers, the same two every hosted log line goes through
/// ([`redact_log_line`]): [`line_names_a_secret`] drops whole lines that assign
/// a credential-bearing name a value, mention a denied name, or carry a
/// database/userinfo URL. Every surviving line then goes through
/// [`redact_secret_values`], which masks credential-shaped *values* a name list
/// cannot see (`AuthError: token ak-…` names nothing). A traceback line that
/// merely says `modal.exception.NotFoundError` survives intact.
///
/// The tail is the *newest* lines: the exception type and message are the last
/// thing a Python traceback prints, so the character budget is spent from the
/// SIGKILL the sidecar's whole process group on drop.
///
/// The production sidecar is `uv run --with modal --python 3.12 <script>`: the
/// Modal client runs in a *grandchild*, so killing the direct child leaves the
/// bake running unattended and can leave a billed sandbox whose id repobox never
/// learned. `repobox-process` solves the same problem for isolated native
/// children with `process_group(0)` at spawn plus `killpg` at teardown; this is
/// the same primitive scoped to one sidecar call.
#[cfg(unix)]
struct SidecarProcessGroup {
    leader: Option<nix::unistd::Pid>,
    armed: bool,
}

#[cfg(unix)]
impl SidecarProcessGroup {
    fn new(pid: Option<u32>) -> Self {
        Self {
            leader: pid
                .and_then(|id| i32::try_from(id).ok())
                .map(nix::unistd::Pid::from_raw),
            armed: true,
        }
    }

    fn kill(&self) {
        let Some(leader) = self.leader.filter(|_| self.armed) else {
            return;
        };
        // `getpgid(pid) == pid` proves the child is still its own group leader,
        // so a recycled pid cannot make this signal someone else's group.
        if nix::unistd::getpgid(Some(leader)).ok() != Some(leader) {
            return;
        }
        let _ = nix::sys::signal::killpg(leader, nix::sys::signal::Signal::SIGKILL);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for SidecarProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Read one `\n`-terminated line into `line`, keeping at most `limit` bytes.
///
/// `tokio::io::Lines::next_line` grows a `String` with no cap, so one remote
/// line — `stack exec -- cat dist/bundle.js` on a minified artifact — became
/// one unbounded host allocation, and
/// [`crate::redact::redact_streamed_log_line`]'s character
/// bound only applied once that line, its `serde_json::Value`, and an owned
/// copy were already resident. Worst for `exec`, where the output is
/// caller-controlled and the budget is an hour, but `logs` reads the same
/// remote-controlled bytes, so both streaming verbs read through this.
///
/// Bytes past the cap are consumed and dropped rather than buffered, so the
/// line still ends where the sidecar ended it and the *next* line is read from
/// the right place. Returns `None` at end of input, otherwise whether the line
/// lost bytes to the cap — a caller must not parse a cut line, and must not
/// mistake one for the structured response.
pub async fn read_capped_line<R>(
    reader: &mut R,
    limit: usize,
    line: &mut Vec<u8>,
) -> std::io::Result<Option<bool>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt as _;

    line.clear();
    let mut read_anything = false;
    let mut truncated = false;
    loop {
        let (consumed, complete) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                // A last line with no trailing newline is still a line.
                return Ok(read_anything.then_some(truncated));
            }
            read_anything = true;
            let newline = available.iter().position(|byte| *byte == b'\n');
            let end = newline.unwrap_or(available.len());
            truncated |= append_capped(line, &available[..end], limit);
            (newline.map_or(end, |index| index + 1), newline.is_some())
        };
        reader.consume(consumed);
        if complete {
            return Ok(Some(truncated));
        }
    }
}

/// Append what fits, report whether anything did not.
fn append_capped(buffer: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    let room = limit.saturating_sub(buffer.len());
    let kept = room.min(chunk.len());
    buffer.extend_from_slice(&chunk[..kept]);
    kept < chunk.len()
}

/// `Child::wait_with_output` by reference.
///
/// The owned version consumes the child, which would leave the timeout path
/// with nothing to signal; keeping the child borrowed lets the caller kill its
/// process group before anything reaps the leader.
async fn wait_with_piped_output(
    child: &mut tokio::process::Child,
) -> std::io::Result<std::process::Output> {
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let read_stdout = async {
        if let Some(pipe) = stdout_pipe.as_mut() {
            pipe.read_to_end(&mut stdout).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let read_stderr = async {
        if let Some(pipe) = stderr_pipe.as_mut() {
            pipe.read_to_end(&mut stderr).await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let (status, out, err) = tokio::join!(child.wait(), read_stdout, read_stderr);
    out?;
    err?;
    Ok(std::process::Output {
        status: status?,
        stdout,
        stderr,
    })
}

async fn run_sidecar(
    spec: &SidecarSpec,
    verb: &str,
    mut command: Command,
    payload: &[u8],
    deadline: Duration,
) -> Result<serde_json::Value> {
    #[cfg(unix)]
    command.process_group(0);
    // Dropping the timed-out future must not leave a bake running unattended.
    command.kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        StackErrorCode::HostedSdkUnavailable.error(
            if error.kind() == std::io::ErrorKind::NotFound {
                "uv is not installed on PATH".to_owned()
            } else {
                format!("could not start the {} sidecar: {error}", spec.label)
            },
        )
    })?;
    // Declared after `child` so it drops *before* it: the group is signalled
    // while the leader is still unreaped, including when this whole future is
    // dropped by an interrupt.
    #[cfg(unix)]
    let mut group = SidecarProcessGroup::new(child.id());
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload).await?;
        stdin.shutdown().await?;
    }
    let Ok(waited) = tokio::time::timeout(deadline, wait_with_piped_output(&mut child)).await
    else {
        // The child is still ours here — `wait_with_output` was avoided so the
        // timeout path can signal the group before anything reaps it.
        #[cfg(unix)]
        {
            group.kill();
            group.disarm();
        }
        let _ = child.kill().await;
        return Err(StackErrorCode::HostedSidecarTimeout.error(format!(
            "the {} sidecar did not finish `{verb}` within {}s and its process group was killed; set `{}` to allow longer",
            spec.label,
            deadline.as_secs(),
            timeout_override_env(spec, verb)
        )));
    };
    let output = waited?;
    // The sidecar exited on its own; nothing is left to signal.
    #[cfg(unix)]
    group.disarm();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let parsed = serde_json::from_str::<serde_json::Value>(line).ok();
    if let Some(response) = &parsed
        && response.get("ok") == Some(&serde_json::Value::Bool(true))
    {
        return Ok(response.clone());
    }
    // The sidecar wraps its whole body, so a structured failure line proves the
    // script ran: only a missing toolchain leaves stdout without one.
    let Some(response) = parsed else {
        return Err(StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(
            format!(
                "uv, Python {}, or the {} SDK could not run `{verb}`",
                spec.python_version, spec.label
            ),
            &stderr,
        )));
    };
    // The sidecar's own `error` string is attacker- and provider-controlled: it
    // carries `str(exc)` for any uncaught exception, which is how a Modal
    // AuthError quoting a token would reach an error envelope and the
    // `hosted_sandbox_unreaped` JSONL event. Mask it on the same terms as
    // stderr before it goes anywhere.
    let unmessaged = format!(
        "the {} sidecar reported a failure without a message",
        spec.label
    );
    let detail = redact_secret_values(
        response
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&unmessaged),
    );
    if response.get("kind").and_then(serde_json::Value::as_str) == Some("sdk_unavailable") {
        return Err(StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(detail, &stderr)));
    }
    // "The control plane answered, and there is no such sandbox" is a different
    // fact from "the control plane could not be asked", and the TTL reap
    // deletes a record on the first and keeps it on the second.
    if response.get("kind").and_then(serde_json::Value::as_str) == Some("sandbox_absent") {
        return Err(StackErrorCode::HostedSandboxAbsent.error(with_stderr_tail(detail, &stderr)));
    }
    Err(StackErrorCode::HostedSidecarFailed.error(with_stderr_tail(
        format!("the {} sidecar failed `{verb}`: {detail}", spec.label),
        &stderr,
    )))
}

/// Run a sidecar verb that answers with a JSONL **stream** instead of one line.
///
/// `run_sidecar` buffers everything and reads the last line, which cannot
/// serve `stack logs --follow`: the point there is that lines reach the agent
/// while the sandbox is still writing them. This reads stdout incrementally and
/// hands each parsed object to `on_event` as it arrives.
///
/// One streaming engine for both streaming verbs. `logs` and `exec` differ in
/// what their events *mean* — a log line versus a command's output line plus a
/// final `result` — but not in how the bytes are read, bounded, cancelled, or
/// turned into a catalog failure, and two implementations of that would be two
/// cancel semantics and two line bounds waiting to drift.
///
/// `keep_stdin_open` is the follow-cancel channel ADR 0001 §11 asks for. The
/// sidecar reads its request as one line and then treats the rest of stdin as a
/// cancel signal: closing this pipe makes it `terminate()` the **remote** exec
/// rather than the sandbox, and without killing this process group (which
/// would not stop the remote exec and could signal a recycled pid). The group
/// kill stays as the backstop for a sidecar that ignores the EOF.
///
/// `deadline` is `None` for a follow, which is unbounded by construction; the
/// operator's `interrupt` is what ends it. That interrupt is handled here
/// rather than by dropping this future, because dropping it would take the
/// process-group kill path — the one thing the ADR rules out as a follow
/// cancel. Instead the pipe is closed, the sidecar is given a bounded grace to
/// cancel the remote exec and exit on its own, and only a sidecar that ignores
/// that is signalled.
pub async fn invoke_streaming<F, C>(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
    keep_stdin_open: bool,
    deadline: Option<Duration>,
    interrupt: C,
    on_event: F,
) -> Result<StreamOutcome>
where
    F: FnMut(&serde_json::Value) -> Result<()>,
    C: std::future::Future<Output = ()>,
{
    invoke_streaming_uncorrected(
        spec,
        verb,
        request,
        keep_stdin_open,
        deadline,
        interrupt,
        on_event,
    )
    .await
    .map_err(|error| retarget_suggestion(error, verb))
}

async fn invoke_streaming_uncorrected<F, C>(
    spec: &SidecarSpec,
    verb: &str,
    request: &serde_json::Value,
    keep_stdin_open: bool,
    deadline: Option<Duration>,
    interrupt: C,
    on_event: F,
) -> Result<StreamOutcome>
where
    F: FnMut(&serde_json::Value) -> Result<()>,
    C: std::future::Future<Output = ()>,
{
    let payload = serde_json::to_vec(request).map_err(|error| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "hosted_sidecar_encode_failed",
            error.to_string(),
        )
    })?;
    let mut command = sidecar_command(spec, verb)?;
    command
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    command.kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        StackErrorCode::HostedSdkUnavailable.error(
            if error.kind() == std::io::ErrorKind::NotFound {
                "uv is not installed on PATH".to_owned()
            } else {
                format!("could not start the {} sidecar: {error}", spec.label)
            },
        )
    })?;
    // Declared after `child` so it drops before it: an interrupt that drops
    // this whole future still signals the group while the leader is unreaped.
    #[cfg(unix)]
    let mut group = SidecarProcessGroup::new(child.id());
    let mut stdin = child.stdin.take();
    if let Some(pipe) = stdin.as_mut() {
        pipe.write_all(&payload).await?;
        // The streaming protocol is one request *line*: the sidecar reads a
        // line rather than to EOF precisely so the pipe can stay open.
        pipe.write_all(b"\n").await?;
        pipe.flush().await?;
    }
    if !keep_stdin_open && let Some(mut pipe) = stdin.take() {
        pipe.shutdown().await?;
    }
    let stderr = child.stderr.take();
    let capture = tokio::spawn(async move {
        let mut buffer = Vec::new();
        if let Some(pipe) = stderr {
            let _ = tokio::io::AsyncReadExt::take(pipe, STREAMED_STDERR_CAPTURE_BYTES)
                .read_to_end(&mut buffer)
                .await;
        }
        buffer
    });
    let progress = StreamProgress::default();
    let stdout = child.stdout.take();
    let ending = {
        let stream = stream_sidecar(spec, verb, stdout, &progress, on_event);
        tokio::pin!(stream);
        tokio::pin!(interrupt);
        if let Some(deadline) = deadline {
            tokio::select! {
                streamed = tokio::time::timeout(deadline, &mut stream) => match streamed {
                    Ok(streamed) => { streamed?; StreamEnd::Finished }
                    Err(_) => StreamEnd::TimedOut,
                },
                () = &mut interrupt => StreamEnd::Interrupted,
            }
        } else {
            tokio::select! {
                streamed = &mut stream => { streamed?; StreamEnd::Finished }
                () = &mut interrupt => StreamEnd::Interrupted,
            }
        }
    };
    if matches!(ending, StreamEnd::TimedOut) {
        #[cfg(unix)]
        {
            group.kill();
            group.disarm();
        }
        let _ = child.kill().await;
        capture.abort();
        return Err(StackErrorCode::HostedSidecarTimeout.error(format!(
            "the {} sidecar did not finish `{verb}` within {}s and its process group was killed; set `{}` to allow longer",
            spec.label,
            deadline.map_or(0, |deadline| deadline.as_secs()),
            timeout_override_env(spec, verb)
        )));
    }
    let interrupted = matches!(ending, StreamEnd::Interrupted);
    // Closing stdin is the cancel: the sidecar reads the rest of the pipe and
    // turns EOF into `terminate()` on the remote exec.
    drop(stdin);
    let status = if let Ok(status) = tokio::time::timeout(FOLLOW_CANCEL_GRACE, child.wait()).await {
        status.ok()
    } else {
        // The sidecar ignored the closed pipe. Only now is the group kill
        // warranted, and it is a backstop against a leaked `uv` on this host,
        // not a way to cancel the remote exec.
        #[cfg(unix)]
        {
            group.kill();
            group.disarm();
        }
        let _ = child.kill().await;
        None
    };
    #[cfg(unix)]
    group.disarm();
    let stderr = capture.await.unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr);
    let StreamProgress { events, failure } = progress;
    if let Some(failure) = failure.into_inner() {
        return Err(sidecar_failure(spec, verb, &failure, &stderr));
    }
    // A cancelled follow ends however the operator ended it: neither a missing
    // toolchain nor a non-zero sidecar exit can be concluded from it.
    if interrupted {
        return Ok(StreamOutcome { interrupted: true });
    }
    if events.get() == 0 {
        return Err(StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(
            format!(
                "uv, Python {}, or the {} SDK could not run `{verb}`",
                spec.python_version, spec.label
            ),
            &stderr,
        )));
    }
    if !status.is_some_and(|status| status.success()) {
        return Err(StackErrorCode::HostedSidecarFailed.error(with_stderr_tail(
            format!(
                "the {} sidecar exited non-zero after streaming `{verb}`",
                spec.label
            ),
            &stderr,
        )));
    }
    Ok(StreamOutcome { interrupted: false })
}

/// How long a cancelled follow waits for the sidecar to act on the closed pipe
/// before the process-group backstop fires.
const FOLLOW_CANCEL_GRACE: Duration = Duration::from_secs(5);

/// How the streaming loop stopped, before any cleanup.
enum StreamEnd {
    Finished,
    Interrupted,
    TimedOut,
}

/// How a streamed sidecar run ended.
pub struct StreamOutcome {
    /// The operator ended it, rather than the sidecar finishing.
    pub interrupted: bool,
}

/// What a streamed run has produced so far.
///
/// Interior mutability because the streaming future is raced against the
/// interrupt: on cancel that future is dropped mid-flight, and the counts it
/// had accumulated still have to be readable.
#[derive(Default)]
struct StreamProgress {
    events: std::cell::Cell<usize>,
    /// The sidecar's own structured failure line, if it emitted one.
    failure: std::cell::RefCell<Option<serde_json::Value>>,
}

async fn stream_sidecar<F>(
    spec: &SidecarSpec,
    verb: &str,
    stdout: Option<tokio::process::ChildStdout>,
    progress: &StreamProgress,
    mut on_event: F,
) -> Result<()>
where
    F: FnMut(&serde_json::Value) -> Result<()>,
{
    let Some(stdout) = stdout else {
        return Err(StackErrorCode::HostedSdkUnavailable.error(format!(
            "the {} sidecar produced no stdout for `{verb}`",
            spec.label
        )));
    };
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut raw = Vec::new();
    while let Some(truncated) = read_capped_line(&mut reader, SIDECAR_LINE_BYTES, &mut raw).await? {
        if truncated {
            // A cut line is not JSON any more. Saying so on the stream is the
            // honest answer: silently dropping it would either lose a line the
            // caller asked for or let a fragment masquerade as the structured
            // response, which is how a lost line becomes a reported success.
            progress.events.set(progress.events.get().saturating_add(1));
            on_event(&serde_json::json!({
                "ok": true,
                "verb": verb,
                "event": "line",
                "stream": "stderr",
                "line": "[sidecar: one line exceeded the host's line bound and was dropped]",
            }))?;
            continue;
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        // Non-JSON noise on stdout is ignored rather than fatal: it proves the
        // script ran, and a warning printed by `uv` must not end a follow.
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        progress.events.set(progress.events.get().saturating_add(1));
        if value.get("ok") != Some(&serde_json::Value::Bool(true)) {
            *progress.failure.borrow_mut() = Some(value);
            return Ok(());
        }
        on_event(&value)?;
    }
    Ok(())
}

/// Turn the sidecar's structured failure line into a catalog error.
///
/// Shared with the buffered path's policy: `str(exc)` is provider-controlled
/// text, so it is masked on the same terms as stderr before it can reach an
/// error envelope.
fn sidecar_failure(
    spec: &SidecarSpec,
    verb: &str,
    failure: &serde_json::Value,
    stderr: &str,
) -> RepoboxError {
    let unmessaged = format!(
        "the {} sidecar reported a failure without a message",
        spec.label
    );
    let detail = redact_secret_values(
        failure
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&unmessaged),
    );
    if failure.get("kind").and_then(serde_json::Value::as_str) == Some("sandbox_absent") {
        return StackErrorCode::HostedSandboxAbsent.error(with_stderr_tail(detail, stderr));
    }
    if failure.get("kind").and_then(serde_json::Value::as_str) == Some("sdk_unavailable") {
        return StackErrorCode::HostedSdkUnavailable.error(with_stderr_tail(detail, stderr));
    }
    StackErrorCode::HostedSidecarFailed.error(with_stderr_tail(
        format!("the {} sidecar failed `{verb}`: {detail}", spec.label),
        stderr,
    ))
}
/// Everything the transport sets on the sidecar child, in order.
///
/// A value rather than a sequence of `command.env` calls so it can be asserted
/// without spawning anything: the workspace forbids `unsafe`, so a test cannot
/// point a spec at a fake binary by setting an environment variable, and the
/// property worth pinning is *which names reach the child* rather than how the
/// `Command` was built.
///
/// This is the seam the live run found empty. The six `REPOBOX_R2_*` keys are
/// read by the sidecar from `os.environ`, and nothing put them there — so a
/// host with Infisical logged in and all six correctly published at
/// `preprod:/repobox` was refused by an error asking for what was already
/// true, and the only invocation that worked wrapped the whole launch in
/// `infisical run`.
fn child_environment<'a>(
    secret_file: Option<&'a Path>,
    environment: &'a BTreeMap<String, String>,
) -> Vec<(&'a str, std::ffi::OsString)> {
    let mut pairs = Vec::with_capacity(environment.len() + 1);
    if let Some(path) = secret_file {
        pairs.push((SECRET_FILE_ENV, path.as_os_str().to_owned()));
    }
    pairs.extend(
        environment
            .iter()
            .map(|(name, value)| (name.as_str(), std::ffi::OsString::from(value))),
    );
    pairs
}

fn sidecar_command(spec: &SidecarSpec, verb: &str) -> Result<Command> {
    if let Some(path) = std::env::var_os(spec.path_env) {
        let path = PathBuf::from(path);
        if path.is_file() {
            let mut command = Command::new(path);
            command.arg(verb);
            return Ok(command);
        }
        return Err(StackErrorCode::HostedSdkUnavailable.error(format!(
            "hosted {} sidecar `{}` is missing",
            spec.label,
            path.display()
        )));
    }
    let script = resolve_sidecar_script(spec)?;
    let mut command = Command::new("uv");
    command
        .args([
            "run",
            "--with",
            spec.package,
            "--python",
            spec.python_version,
        ])
        .arg(&script)
        .arg(verb);
    apply_shared_python_path(&mut command);
    Ok(command)
}

/// Put the shared Python modules on the sidecar's import path.
///
/// `allowlist.py` and `ignore.py` live in `repobox-runtime-hosted/python`, not
/// beside any sidecar script, so a source checkout has to be told where they
/// are. Python already supplies the script's own directory as `sys.path[0]`,
/// which is where a packaged install finds the copies written next to the
/// materialized script, so this only adds the source directory and only when
/// it exists. An operator's own `PYTHONPATH` is preserved *after* ours: a
/// stray `allowlist.py` on their path must not outrank the shipped one.
fn apply_shared_python_path(command: &mut Command) {
    let shared = PathBuf::from(crate::python::SHARED_PYTHON_DIR);
    if !shared.is_dir() {
        return;
    }
    let existing = std::env::var_os("PYTHONPATH");
    let joined = match existing {
        Some(existing) if !existing.is_empty() => {
            let mut entries = vec![shared];
            entries.extend(std::env::split_paths(&existing));
            std::env::join_paths(entries).ok()
        }
        _ => Some(shared.into_os_string()),
    };
    if let Some(joined) = joined {
        command.env("PYTHONPATH", joined);
    }
}

pub fn resolve_sidecar_script(spec: &SidecarSpec) -> Result<PathBuf> {
    resolve_sidecar_script_from(
        spec,
        &sidecar_search_paths(spec),
        &embedded_sidecar_cache_dir(spec),
    )
}

fn sidecar_search_paths(spec: &SidecarSpec) -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(spec.source_python_dir).join(spec.script_file_name)];
    if let Ok(executable) = std::env::current_exe()
        && let Some(parent) = executable.parent()
    {
        paths.push(parent.join(spec.script_file_name));
        paths.push(parent.join("python").join(spec.script_file_name));
        if let Some(prefix) = parent.parent() {
            paths.push(
                prefix
                    .join("share/repobox/python")
                    .join(spec.script_file_name),
            );
        }
    }
    paths
}

fn embedded_sidecar_cache_dir(spec: &SidecarSpec) -> PathBuf {
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(cache).join(format!("repobox/{}", spec.cache_dir_name));
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(format!(".cache/repobox/{}", spec.cache_dir_name));
    }
    std::env::temp_dir().join(format!("repobox-{}", spec.cache_dir_name))
}

pub fn resolve_sidecar_script_from(
    spec: &SidecarSpec,
    candidates: &[PathBuf],
    cache_dir: &Path,
) -> Result<PathBuf> {
    if let Some(path) = candidates.iter().find(|path| path.is_file()) {
        return Ok(path.clone());
    }
    materialize_embedded_sidecar(spec, cache_dir)
}

pub fn materialize_embedded_sidecar(spec: &SidecarSpec, directory: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(directory).map_err(|error| sidecar_cache_error(spec, error))?;
    let digest = Sha256::digest(spec.embedded_script.as_bytes());
    let path = directory.join(format!(
        "{}-{}.py",
        spec.script_stem,
        hex::encode(&digest[..16])
    ));
    if path.is_file() {
        write_embedded_extras(spec, directory)?;
        return Ok(path);
    }
    let temporary = directory.join(format!(
        "{}-{}.tmp-{}",
        spec.script_stem,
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
        file.write_all(spec.embedded_script.as_bytes())?;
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
    written.map_err(|error| sidecar_cache_error(spec, error))?;
    write_embedded_extras(spec, directory)?;
    Ok(path)
}

/// Write the files the embedded script imports beside it, unchanged ones skipped.
fn write_embedded_extras(spec: &SidecarSpec, directory: &Path) -> Result<()> {
    for (name, contents) in spec.embedded_extras {
        let path = directory.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(*contents) {
            continue;
        }
        let stem = name.rsplit_once('.').map_or(*name, |(stem, _)| stem);
        let temporary = directory.join(format!("{stem}-{}.tmp", uuid::Uuid::new_v4()));
        let written = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).write(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temporary, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written.map_err(|error| sidecar_cache_error(spec, error))?;
    }
    Ok(())
}

fn sidecar_cache_error(spec: &SidecarSpec, error: std::io::Error) -> repobox_core::RepoboxError {
    StackErrorCode::HostedSdkUnavailable.error(format!(
        "could not cache the hosted {} sidecar: {error}",
        spec.label
    ))
}

#[cfg(test)]
mod child_environment_tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::{SECRET_FILE_ENV, child_environment};

    /// The transport hands the sidecar exactly the names it was given, and
    /// nothing else.
    ///
    /// The defect this pins: `dump_fetch`'s six `REPOBOX_R2_*` keys reach the
    /// object client through `os.environ`, and before this landed nothing on
    /// the Rust side wrote them there. The Python half was tested against a
    /// fake boto3 with the keys already exported by the test harness, so the
    /// missing wiring was invisible from both sides at once.
    #[test]
    fn every_named_value_reaches_the_child_and_no_other_does() {
        assert!(child_environment(None, &BTreeMap::new()).is_empty());

        let keys = BTreeMap::from([
            (
                "REPOBOX_R2_BUCKET".to_owned(),
                "neura-loki-preprod".to_owned(),
            ),
            (
                "REPOBOX_R2_SECRET_ACCESS_KEY".to_owned(),
                "zzz-bucket-scoped-secret-zzz".to_owned(),
            ),
        ]);
        let bundle = Path::new("/tmp/repobox/bundle.json");
        let pairs = child_environment(Some(bundle), &keys);

        let names = pairs.iter().map(|(name, _)| *name).collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![
                SECRET_FILE_ENV,
                "REPOBOX_R2_BUCKET",
                "REPOBOX_R2_SECRET_ACCESS_KEY"
            ],
            "the secret file first, then the named values, and nothing invented"
        );
        assert_eq!(pairs[0].1, bundle.as_os_str());
        assert_eq!(pairs[2].1, "zzz-bucket-scoped-secret-zzz");

        // The two channels stay separate: a key travels in the child's
        // environment and never in the request the transport writes to stdin,
        // which is what keeps it out of every event, record and log line.
        let request = serde_json::json!({"sandbox_id": "sb-1", "source_env": "preprod"});
        assert!(!request.to_string().contains("zzz-bucket-scoped-secret-zzz"));
    }
}
