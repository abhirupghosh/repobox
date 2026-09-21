"""Daytona sidecar. The API key comes from env, never argv or stdin.

One short-lived process per verb: `Daytona()` opens a WebSocket at construction
and the sync client has no `close()`, so this script flushes stdout and calls
`os._exit(0)` rather than returning from `main()` and letting a lingering
dispatcher thread hold the process open.

Ported from `spike/spikelib/client.py` and `spike.py`'s `cmd_up`/`cmd_down`,
which ran these calls against a live account on 2026-09-19. Where this file and
the design document disagreed, the sandbox won.
"""
from __future__ import annotations

import hashlib
import json
import os
import shlex
import sys
import tempfile
import threading
import uuid

# The allowlist, the supervisor-control names and the deny list come from the
# shared module and from nowhere else. There is deliberately no inline
# fallback: an inline copy is a second source of truth that stays right until
# the moment it matters. The host puts the module on PYTHONPATH in a source
# checkout and writes it beside this script in a packaged install.
_IMPORT_ERROR = None
try:
    from allowlist import (
        DENY_EXACT,
        SECRET_ALLOWLIST,
        SUPERVISOR_BOOT,
        SUPERVISOR_CONTROL,
    )
except ImportError as error:  # pragma: no cover - exercised by a Rust test
    _IMPORT_ERROR = error


_EMIT_LOCK = threading.Lock()


def emit(payload: dict) -> None:
    # `logs` emits from an asyncio event loop while the cancel watcher runs on
    # its own thread, so the writes are serialized: a half-written JSONL line
    # is a parse failure the launcher reads as a missing toolchain.
    line = json.dumps(payload, separators=(",", ":"))
    with _EMIT_LOCK:
        print(line, flush=True)


def fail(message: str, kind: str = "sidecar_failed") -> None:
    # `kind` is the launcher's discriminator. `sandbox_absent` and
    # `sdk_unavailable` are read by the shared transport and mapped to their own
    # catalog codes; everything else becomes `hosted_sidecar_failed`. Absence of
    # any JSON line at all is what the launcher reads as a missing toolchain, so
    # every in-script failure goes through here.
    emit({"ok": False, "error": message, "kind": kind})
    raise SystemExit(1)


if _IMPORT_ERROR is not None:  # pragma: no cover - exercised by a Rust test
    fail(
        "the shared hosted allowlist module could not be imported "
        f"({_IMPORT_ERROR}); reinstall repobox rather than running with an "
        "unaudited secret allowlist",
        kind="sidecar_failed",
    )


def accepted_from_dict(name: str) -> bool:
    if name in DENY_EXACT or name.startswith("RAILWAY_"):
        return False
    return (
        name == "DATABASE_URL"
        or name in SECRET_ALLOWLIST
        or name in SUPERVISOR_CONTROL
        or name in SUPERVISOR_BOOT
    )


def load_secret_dict() -> dict[str, str]:
    """The 0600 bundle the host wrote, narrowed to the shared allowlist.

    Unlinked on every exit from this function, including a decode failure: a
    bundle that outlives the process it was written for is the orphan class the
    host's own sweep exists to clear.
    """
    path = os.environ.get("REPOBOX_MODAL_SECRET_FILE")
    if not path:
        return {}
    payload: dict[str, str] = {}
    try:
        with open(path, encoding="utf-8") as handle:
            loaded = json.load(handle)
        if isinstance(loaded, dict):
            payload = {str(key): str(value) for key, value in loaded.items()}
    finally:
        try:
            os.unlink(path)
        except OSError:
            pass
    return {key: value for key, value in payload.items() if accepted_from_dict(key)}


# Absence is typed here, never string-matched. `modal_sidecar.py`'s
# ABSENT_MARKERS substring table does not port: Modal raises untyped
# exceptions, Daytona gives a class plus a status code. The invariant the
# substring table protected does port unchanged — the delete verb and the
# recovery ladder must never disagree about what counts as gone, because one of
# them concluding "gone" where the other concludes "unknown" is how a live
# sandbox loses the record that is its only handle.
def looks_absent(exc: BaseException) -> bool:
    try:
        from daytona import DaytonaNotFoundError
    except ImportError:  # pragma: no cover
        DaytonaNotFoundError = ()  # type: ignore[assignment]
    return isinstance(exc, DaytonaNotFoundError) or (
        getattr(exc, "status_code", None) == 404
    )


# The 23-variant `SandboxState` collapsed to the six repobox reports. Pinned
# equal to `lifecycle.rs`'s table by a Rust test that executes this module, so
# the two cannot drift. `paused`/`pausing` are deliberately absent: pause is
# unreachable for container sandboxes, and an arm that cannot run in production
# is an invitation to test a fiction.
REPOBOX_STATES = {
    "creating": "creating",
    "pulling_snapshot": "creating",
    "building_snapshot": "creating",
    "pending_build": "creating",
    "restoring": "creating",
    "resuming": "creating",
    "starting": "creating",
    "snapshotting": "creating",
    "forking": "creating",
    "resizing": "creating",
    "started": "running",
    "stopped": "stopped",
    "stopping": "stopped",
    "archiving": "stopped",
    "archived": "archived",
    "error": "failed",
    "build_failed": "failed",
    # `destroying`/`destroyed` are NOT `absent`: only a 404 on a later lookup
    # proves that, and an accepted delete is not an observed absence.
    "destroying": "stopped",
    "destroyed": "stopped",
    "unknown": "creating",
}


def state_token(state) -> str:
    """The wire spelling of a `SandboxState`, whatever the SDK hands back.

    The enum is a `str` subclass in the real SDK and a plain string in the fake,
    and `str(SandboxState.STARTED)` can render as `SandboxState.STARTED` on some
    Python versions. `.value` first, then the tail after the last dot.
    """
    raw = getattr(state, "value", state)
    text = str(raw or "").strip()
    return text.rsplit(".", 1)[-1].lower()


def repobox_state(state) -> str:
    return REPOBOX_STATES.get(state_token(state), "creating")


def build_client():
    """Construct `Daytona` with an explicit config.

    `DaytonaEnvReader` parses `.env` and `.env.local` from the **current working
    directory** (`daytona/_utils/env.py:12-33`), and this sidecar runs with a
    developer's worktree as cwd. A stray `.env` there could silently redirect
    which Daytona account repobox launches into, so every field is passed
    explicitly and the key is read from the process environment only. This is a
    security requirement, not a style one.
    """
    try:
        from daytona import Daytona, DaytonaConfig
    except ImportError as exc:
        fail(f"daytona sdk unavailable: {exc}", kind="sdk_unavailable")
    api_key = os.environ.get("DAYTONA_API_KEY", "").strip()
    if not api_key:
        fail(
            "DAYTONA_API_KEY is not set in the environment that runs repobox; "
            "it is never read from a .env file and never injected into a sandbox",
            kind="api_key_missing",
        )
    return Daytona(
        DaytonaConfig(
            api_key=api_key,
            api_url=os.environ.get("DAYTONA_API_URL") or None,
            target=os.environ.get("DAYTONA_TARGET") or None,
            organization_id=os.environ.get("DAYTONA_ORGANIZATION_ID") or None,
            # `DaytonaConfig:65-67` recommends no cap when many concurrent
            # long-lived `process.exec` calls are in flight.
            connection_pool_maxsize=None,
        )
    )


def get_sandbox(daytona, sandbox_id: str):
    """One lookup, with 404 classified as absence and nothing else."""
    try:
        return daytona.get(sandbox_id)
    except BaseException as exc:  # noqa: BLE001 - classified, then re-reported
        if looks_absent(exc):
            return None
        fail(f"sandbox lookup failed: {type(exc).__name__}: {exc}")
    return None


def require_sandbox_id(request: dict) -> str:
    sandbox_id = request.get("sandbox_id")
    if not isinstance(sandbox_id, str) or not sandbox_id.strip():
        fail("this verb requires a non-empty sandbox_id")
    return sandbox_id.strip()


def https_without_query(url: str) -> str:
    cleaned = str(url or "").split("?", 1)[0].split("#", 1)[0].strip()
    return cleaned if cleaned.startswith("https://") else ""


def standard_hostnames(sandbox, ports) -> dict:
    """`{port: https url}` read from `get_preview_link`, never composed.

    The measured format is `{port}-{sandboxId}.<proxy-domain>` and it is stable
    across stop/start because the sandbox id is invariant — but the proxy domain
    is the control plane's to choose, so it is read rather than assembled. The
    **token** that link also carries is deliberately dropped here: it rotates on
    every stop/start, so a persisted copy is a stale credential by the next
    resume.
    """
    hosts: dict[str, str] = {}
    for port in ports:
        try:
            link = sandbox.get_preview_link(int(port))
        except BaseException as exc:  # noqa: BLE001 - a missing preview is not a death
            fail(f"preview link for port {port} failed: {type(exc).__name__}: {exc}")
        url = https_without_query(getattr(link, "url", ""))
        if not url:
            fail(f"preview link for port {port} is not https without a query")
        hosts[str(port)] = url
    return hosts


def supervisor_axis(sandbox, session_id, command_id) -> dict:
    """`not_started` / `running` / `exited` / `unknown` for the boot session.

    The sandbox being `started` says nothing about whether the stack inside it
    is alive: nginx is `exec`'d last by the supervisor, so a failure at any
    earlier step leaves `:8080` answering 502 forever while the control plane
    reports a perfectly healthy sandbox.

    An unreadable exit code is `unknown`, never `exited`. Reporting a failure to
    read as a clean exit is how PR7's readiness gate would abandon a healthy
    boot.
    """
    if not session_id or not command_id:
        return {"status": "not_started", "exit_code": None}
    try:
        command = sandbox.process.get_session_command(str(session_id), str(command_id))
    except BaseException as exc:  # noqa: BLE001 - a failed read is not a verdict
        return {"status": "unknown", "exit_code": None, "reason": type(exc).__name__}
    if not hasattr(command, "exit_code"):
        return {"status": "unknown", "exit_code": None}
    exit_code = command.exit_code
    if exit_code is None:
        return {"status": "running", "exit_code": None}
    try:
        return {"status": "exited", "exit_code": int(exit_code)}
    except (TypeError, ValueError):
        return {"status": "unknown", "exit_code": None}


# ---------------------------------------------------------------------------
# The two streaming verbs: `exec` and `logs`.
#
# Both run inside a Daytona *session*, which is the only surface that separates
# stdout from stderr and surfaces a real exit code (`11-risk-probes.md`
# experiment 5). `process.exec` does neither: it collapses both streams into one
# buffered string, so it is reserved for the launcher's own short commands and
# never for a caller's `stack exec`.
# ---------------------------------------------------------------------------

# Where the certified image mounts the workspace checkout, and the directory an
# agent's argv is written relative to. Echoed back on the `result` event so the
# launcher can refuse a command that ran somewhere else.
EXEC_WORKDIR = "/workspace/platform"

# Bound on one emitted line, in characters. Equal to `modal_sidecar.py`'s
# `STREAM_LINE_CHARS` and to the host's `SIDECAR_STREAM_LINE_CHARS`, and
# deliberately wider than the 8000-character display bound so the host's secret
# classifier sees a whole line before anything truncates it for display.
STREAM_LINE_CHARS = 20_000

# A remote `tail -n N` must not be able to hand the launcher an unbounded first
# burst; `--follow` is bounded by the host closing stdin.
MAX_TAIL_LINES = 10_000

# The certified supervisor's log surface: `modal_neura_start.sh` sets
# `LOG_DIR=/tmp/neura-logs` and every long-running child redirects into it.
# Kept equal to the Rust `HOSTED_LOG_SOURCES` table; drift fails a parity test.
LOG_DIR = "/tmp/neura-logs"

LOG_SOURCES = {
    "alembic": "alembic.log",
    "api": "api.log",
    "branch-baseline": "branch-baseline.log",
    "frontend": "frontend.log",
    "frontend-build": "frontend-build.log",
    "minio": "minio.log",
    "nginx": "nginx.log",
    "nginx-access": "nginx-access.log",
    "pg-restore": "pg-restore.log",
    "postgres": "postgres.log",
    "rls-gate-post": "rls-gate-post.log",
    "seed": "seed.log",
    "supervisor": "supervisor.log",
    "temporal": "temporal.log",
    "temporal-worker": "temporal-worker.log",
    "tenant-probe-baseline": "tenant-probe-baseline.log",
    "tenant-probe-post": "tenant-probe-post.log",
}

# MEASURED 2026-09-19: a session's raw `output` multiplexes both streams, and
# each LINE carries a three-byte prefix naming the stream it came from.
# `r.output == '\x01\x01\x01out\n\x02\x02\x02err\n'`.
STDOUT_MARKER = "\x01\x01\x01"
STDERR_MARKER = "\x02\x02\x02"

# Which verbs leave stdin open after their request line. See `read_request`.
STREAMING_VERBS = ("exec", "logs")


def bounded_line(line: str) -> str:
    """One emitted line, capped. The cap is this process's, not the vendor's.

    The "cat incident" (`01-boot-contract.md` §7) was a single enormous line
    read whole into memory. The SDK drains the WebSocket and calls the handlers
    inline, so backpressure is natural here and no queue is needed — but the
    per-line cap is a property of the host process and is kept regardless.
    """
    line = line.rstrip("\r\n")
    if len(line) > STREAM_LINE_CHARS:
        return line[:STREAM_LINE_CHARS] + "…"
    return line


def demultiplex_session_output(raw: str):
    """Split a session's multiplexed `output` into `(stream, line)` pairs.

    Parsing the markers rather than making a second round trip for
    `get_session_command_logs`: the synchronous execute already returned the
    whole thing, and a second call is one more chance to read a session that a
    concurrent teardown has already removed.

    A line with no marker keeps the stream the previous line had, which is what
    a server that stopped multiplexing would produce; the first such line is
    stdout, because an unmarked stream is the one `process.exec` returns and
    that one is stdout.
    """
    pairs = []
    stream = "stdout"
    for segment in str(raw or "").split("\n"):
        while True:
            if segment.startswith(STDOUT_MARKER):
                stream, segment = "stdout", segment[len(STDOUT_MARKER):]
                continue
            if segment.startswith(STDERR_MARKER):
                stream, segment = "stderr", segment[len(STDERR_MARKER):]
                continue
            break
        if segment:
            pairs.append((stream, bounded_line(segment)))
    return pairs


def normalized_returncode(returncode):
    """A remote wait status the launcher can use as its own process exit code.

    Ported unchanged from `modal_sidecar.py`, including its refusal to invent
    one: `None` means the status was unreadable, the key is omitted, and the
    launcher's fail-closed guard runs. Inventing a 1 there would have an agent
    read `exit 1` plus a `result` receipt and conclude its test suite failed
    when the truth is that nothing could be read. `bool` is an `int` in Python
    and is not a wait status, so it is refused too.
    """
    if isinstance(returncode, bool) or not isinstance(returncode, int):
        return None
    if returncode < 0:
        returncode = 128 + (-returncode)
    if returncode < 0 or returncode > 255:
        return 1
    return returncode


def session_command(argv, workdir: str, env: dict) -> str:
    """The one argv-vector-to-shell-string point in repobox.

    `SessionExecuteRequest.command` is a `StrictStr` and there is no argv field
    anywhere in the toolbox wire models, so the vector repobox carries the whole
    way down has to be flattened exactly once, at the last possible moment, in
    the one place that has to do it. `shlex.join` is that point and there is no
    other: quoting in Rust would mean two implementations of shell quoting and a
    JSON payload that is already a shell string.

    The workdir is quoted the same way. There is deliberately **no** `exec`
    before the command: MEASURED 2026-09-20, `cd X && exec <cmd>` in a session
    replaces the session's own persistent shell, the toolbox never observes the
    command completing, and `execute_session_command` times out at the proxy
    after its full read budget — 30s of a 30s budget, reproduced twice, against
    a command that takes 0.19s without it. `cd X && <cmd>` returns the command's
    own exit code (3 for a command that exits 3, on both the synchronous
    response and `get_session_command`), so the `exec` bought nothing and cost
    the whole verb. `03-crate-design.md` §8.1 prescribes the `exec` form; it is
    wrong for a session.
    """
    prefix = []
    for name in sorted(env):
        if not name or "=" in name or not name.replace("_", "").isalnum():
            fail(f"exec refuses an unusable environment variable name: {name!r}")
        prefix.append(f"{name}={env[name]}")
    if prefix:
        return (
            f"cd {shlex.quote(workdir)} && env "
            f"{shlex.join(prefix)} {shlex.join(argv)}"
        )
    return f"cd {shlex.quote(workdir)} && {shlex.join(argv)}"


def require_argv(request: dict):
    argv = request.get("argv")
    if (
        not isinstance(argv, list)
        or not argv
        or not all(isinstance(item, str) for item in argv)
    ):
        fail("exec requires a non-empty argv array of strings")
    return argv


def exec_env(request: dict) -> dict:
    env = request.get("env") or {}
    if not isinstance(env, dict):
        fail("exec env must be an object of strings")
    # No secret ever rides this path. The sandbox already holds the environment
    # its launch injected, and the audit's finding was precisely a `stack exec`
    # that carried the full preprod bundle from the host.
    return {str(key): str(value) for key, value in env.items()}


def open_session(sandbox, prefix: str) -> str:
    session_id = f"repobox-{prefix}-{uuid.uuid4()}"
    try:
        sandbox.process.create_session(session_id)
    except BaseException as exc:  # noqa: BLE001 - report, never guess
        fail(f"{prefix} could not create a session: {type(exc).__name__}: {exc}")
    return session_id


def close_session(sandbox, session_id: str) -> None:
    """Delete the session repobox created. Idempotent, and never fatal.

    MEASURED: `delete_session` does kill a running command, which is what makes
    it the follow-cancel. A session that has already ended raises, and that
    means the command finished first — not that anything failed.
    """
    try:
        sandbox.process.delete_session(session_id)
    except BaseException:  # noqa: BLE001 - already gone is success
        pass


def session_exit_code(sandbox, session_id: str, command_id):
    """The command's exit code, read back from the session record.

    `exit_code` is only populated on `SessionExecuteResponse` for a synchronous
    run, so the async path has to read it here. An unreadable status returns
    `None` and the caller omits the key: the sidecar does not fabricate an exit
    code.
    """
    try:
        command = sandbox.process.get_session_command(session_id, str(command_id))
    except BaseException:  # noqa: BLE001 - an unreadable status is not a zero
        return None
    return normalized_returncode(getattr(command, "exit_code", None))


def verb_exec(daytona, request: dict) -> None:
    """Run a caller's argv in the sandbox and stream what it printed.

    The envelope is `modal_sidecar.py`'s, event for event, so the Rust `exec`
    path is a port rather than a second implementation: `line` events carrying
    `{stream, line}`, then one `result` carrying `{sandbox_id, argv_head,
    workdir, returncode}` and `output_truncated` when output was lost.

    **It streams.** The first version ran `run_async=False` and demultiplexed
    the single buffered `output` string at the end, on the reasoning that the
    whole response had already arrived and a second round trip was one more
    chance to read a session a concurrent teardown had removed. That reasoning
    holds for a command that finishes quickly and is wrong for every other one:
    the caller sees nothing until the command exits, and a command that
    outlives the toolbox's synchronous read budget fails while discarding
    everything it had already printed — which is exactly when its output is
    worth the most. `run_async=True` plus `get_session_command_logs_async` is
    the same machinery `logs` uses, so this is one mechanism rather than two,
    and the exit code still comes from `get_session_command` afterwards.
    """
    import asyncio

    argv = require_argv(request)
    sandbox_id = require_sandbox_id(request)
    workdir = str(request.get("workdir") or EXEC_WORKDIR)
    env = exec_env(request)
    try:
        timeout_s = int(request.get("exec_timeout_seconds") or 3600)
    except (TypeError, ValueError):
        fail("exec_timeout_seconds must be an integer")
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    from daytona import SessionExecuteRequest

    session_id = open_session(sandbox, "exec")
    started = None
    truncated = False
    try:
        try:
            started = sandbox.process.execute_session_command(
                session_id,
                SessionExecuteRequest(
                    command=session_command(argv, workdir, env),
                    run_async=True,
                ),
                timeout=timeout_s,
            )
        except BaseException as exc:  # noqa: BLE001 - report, never guess
            fail(f"exec failed: {type(exc).__name__}: {exc}")
        # Deliberately NO `cancel_on_stdin_close` here, unlike `logs`. The
        # launcher closes this verb's stdin the instant the request line is
        # written (`exec.rs`: `keep_stdin_open = false`), because a hosted exec
        # has no pipe cancel channel — the remote command carries its own
        # budget. Watching stdin would therefore cancel every exec at once.
        command_id = getattr(started, "cmd_id", None)

        def pump(stream: str):
            def handler(chunk) -> None:
                if isinstance(chunk, bytes):
                    chunk = chunk.decode("utf-8", "replace")
                for line in str(chunk).split("\n"):
                    if line:
                        emit({
                            "ok": True,
                            "verb": "exec",
                            "event": "line",
                            "stream": stream,
                            "line": bounded_line(line),
                        })

            return handler

        try:
            asyncio.run(
                sandbox.process.get_session_command_logs_async(
                    session_id, str(command_id), pump("stdout"), pump("stderr")
                )
            )
        except BaseException:  # noqa: BLE001 - a broken stream loses output
            # Not a failure of the command, and not silence either: the
            # caller has to know that what it read is incomplete before it
            # decides anything on the strength of it.
            truncated = True
        returncode = session_exit_code(sandbox, session_id, command_id)
    finally:
        close_session(sandbox, session_id)
    payload = {
        "ok": True,
        "verb": "exec",
        # The launcher reads a stream of events, so the last one has to name
        # itself: without this it is indistinguishable from a `line`.
        "event": "result",
        "sandbox_id": sandbox_id,
        "argv_head": argv[0],
        # Echoed so the launcher can verify the promise it printed in the
        # preview rather than assume it across a process boundary.
        "workdir": workdir,
    }
    if returncode is not None:
        payload["returncode"] = returncode
    if truncated:
        payload["output_truncated"] = True
    emit(payload)


def cancel_on_stdin_close(sandbox, session_id: str, cancelled) -> None:
    """Delete the session when the host closes stdin.

    The host keeps stdin open for the life of a follow and closes it to cancel.
    `delete_session` is what that turns into, and it is the one call MEASURED to
    kill the running child. The sidecar's own process group is never signalled:
    that would not stop anything inside the sandbox.
    """

    def watch() -> None:
        try:
            sys.stdin.read()
        except BaseException:  # noqa: BLE001 - any read failure means "cancel"
            pass
        cancelled.set()
        close_session(sandbox, session_id)

    threading.Thread(target=watch, daemon=True).start()


def verb_logs(daytona, request: dict) -> None:
    """Tail one certified log file, optionally following it.

    The first streaming verb in this sidecar. `get_session_command_logs_async`
    is a genuine `async def` on the synchronous class and takes FOUR arguments
    (`session_id, command_id, on_stdout, on_stderr`) — one handler raises — so
    it is wrapped in `asyncio.run` here. It returns when the command exits, so
    it is a live tail rather than a poll.
    """
    import asyncio

    source = request.get("source")
    if source not in LOG_SOURCES:
        fail(f"unknown hosted log source: {source!r}")
    sandbox_id = require_sandbox_id(request)
    try:
        tail = int(request.get("tail") or 0)
    except (TypeError, ValueError):
        fail("logs tail must be an integer")
    tail = max(0, min(tail, MAX_TAIL_LINES))
    follow = bool(request.get("follow"))
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    from daytona import SessionExecuteRequest

    argv = ["tail", "-n", str(tail)]
    if follow:
        # `-F` (not `-f`) so a log the supervisor has not created yet is picked
        # up when it appears, instead of failing the whole follow.
        argv.append("-F")
    argv.append(f"{LOG_DIR}/{LOG_SOURCES[source]}")
    session_id = open_session(sandbox, "logs")
    cancelled = threading.Event()
    try:
        try:
            started = sandbox.process.execute_session_command(
                session_id,
                SessionExecuteRequest(command=shlex.join(argv), run_async=True),
            )
        except BaseException as exc:  # noqa: BLE001 - report, never guess
            fail(f"logs exec failed: {type(exc).__name__}: {exc}")
        if follow:
            cancel_on_stdin_close(sandbox, session_id, cancelled)
        command_id = getattr(started, "cmd_id", None)

        def pump(stream: str):
            def handler(chunk) -> None:
                if isinstance(chunk, bytes):
                    chunk = chunk.decode("utf-8", "replace")
                for line in str(chunk).split("\n"):
                    if line:
                        emit({
                            "ok": True,
                            "verb": "logs",
                            "event": "line",
                            "stream": stream,
                            "line": bounded_line(line),
                        })

            return handler

        try:
            asyncio.run(
                sandbox.process.get_session_command_logs_async(
                    session_id, str(command_id), pump("stdout"), pump("stderr")
                )
            )
        except BaseException as exc:  # noqa: BLE001 - a broken stream is EOF
            if not cancelled.is_set():
                emit({
                    "ok": True,
                    "verb": "logs",
                    "event": "stream_error",
                    "stream": "stderr",
                    "line": f"[log stream ended: {type(exc).__name__}]",
                })
        returncode = None if cancelled.is_set() else session_exit_code(
            sandbox, session_id, command_id
        )
    finally:
        close_session(sandbox, session_id)
    emit({
        "ok": True,
        "verb": "logs",
        "event": "eof",
        "source": source,
        "returncode": returncode,
    })


def read_request(verb: str) -> dict:
    """One JSON request from stdin.

    Every buffered verb reads to EOF, which is the shape the launcher has
    always written. A streaming verb reads exactly one line and leaves the pipe
    open, because for a follow the rest of stdin is the cancel channel
    (`repobox-runtime-hosted/src/sidecar.rs`'s stdin-as-cancel convention).
    """
    raw = sys.stdin.readline() if verb in STREAMING_VERBS else sys.stdin.read()
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        fail(f"invalid sidecar request: {exc}")
    return {}


def result(data: dict) -> None:
    emit({"ok": True, "event": "result", "data": data})


def verb_reserve(request: dict) -> None:
    """Compose the label set `create` stamps and a later launch finds by. No network.

    `launch_id` is in the set because it is the only label that identifies ONE
    launch. The other three are shared by every sandbox this host ever made for
    this workspace and environment, so a recovery keyed on them would match a
    live sandbox belonging to a different launch — and the thing `recover` is
    reached for is deciding whether to adopt a sandbox id into a record.
    """
    result(
        {
            "reserved": True,
            "labels": {
                "purpose": "repobox-hosted",
                "workspace_id": str(request.get("workspace_id") or ""),
                "environment": str(request.get("environment") or ""),
                "host_id": str(request.get("host_id") or ""),
                "launch_id": str(request.get("launch_id") or ""),
            },
        }
    )


def verb_create(daytona, request: dict) -> None:
    from daytona import CreateSandboxFromSnapshotParams

    snapshot = str(request.get("snapshot") or "").strip()
    if not snapshot:
        fail("create requires a snapshot name")
    intervals = request.get("intervals") or {}
    # No defaults here on purpose. The four interval values live in
    # `lifecycle.rs` and reach this script only through the request: a default
    # spelled here would be a second source of truth for whether a sandbox
    # auto-deletes, and the one that won would be the one nobody read.
    missing = [
        name
        for name in (
            "ttl_minutes",
            "auto_stop_interval",
            "auto_archive_interval",
            "auto_delete_interval",
        )
        if name not in intervals
    ]
    if missing:
        fail(f"create requires every lifecycle interval; missing {', '.join(missing)}")
    env_vars = load_secret_dict()
    for name in env_vars:
        # Belt and braces over `accepted_from_dict`: the deny list is the one
        # rule whose failure hands a sandbox the credential that can delete it.
        if name.startswith("DAYTONA_"):
            fail(f"refusing to inject the control-plane name {name} into a sandbox")
    try:
        sandbox = daytona.create(
            CreateSandboxFromSnapshotParams(
                snapshot=snapshot,
                labels=request.get("labels") or {},
                env_vars=env_vars,
                # §7.1, all four confirmed live. `Resources` is NOT passed: on
                # the from-snapshot path it is silently ignored
                # (`daytona/_sync/daytona.py:558-570`), so every sandbox would
                # come up at the account default with nothing saying so. Shape
                # belongs to the snapshot (PR10). `os_user` is omitted because
                # the certified supervisor needs root, and `auto_pause_interval`
                # is never set because pause is unreachable for container
                # sandboxes.
                ttl_minutes=int(intervals["ttl_minutes"]),
                auto_stop_interval=int(intervals["auto_stop_interval"]),
                auto_archive_interval=int(intervals["auto_archive_interval"]),
                auto_delete_interval=int(intervals["auto_delete_interval"]),
                ephemeral=bool(request.get("ephemeral", False)),
                public=bool(request.get("public", False)),
            ),
            timeout=int(request.get("timeout_s") or 0),
        )
    except BaseException as exc:  # noqa: BLE001 - a refused create is a normal failure
        fail(f"create failed: {type(exc).__name__}: {exc}", kind="create_failed")
    ports = request.get("ports") or [8080, 9000]
    result(
        {
            "sandbox_id": str(sandbox.id),
            "sandbox_name": str(getattr(sandbox, "name", "") or sandbox.id),
            "state": state_token(sandbox.state),
            "repobox_state": repobox_state(sandbox.state),
            "preview_hosts": standard_hostnames(sandbox, ports),
            "ports": [int(port) for port in ports],
            "public": bool(request.get("public", False)),
            "env_var_names": sorted(env_vars),
        }
    )


def verb_start(daytona, request: dict) -> None:
    sandbox_id = require_sandbox_id(request)
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    resumed = repobox_state(sandbox.state) != "running"
    if resumed:
        try:
            sandbox.start(timeout=int(request.get("timeout_s") or 0))
        except BaseException as exc:  # noqa: BLE001
            if looks_absent(exc):
                fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
            fail(f"start failed: {type(exc).__name__}: {exc}")
        sandbox.refresh_data()
    ports = request.get("ports") or [8080, 9000]
    result(
        {
            "sandbox_id": sandbox_id,
            "state": state_token(sandbox.state),
            "repobox_state": repobox_state(sandbox.state),
            "resumed": resumed,
            # Re-read rather than trusted from the record: the hostname is
            # stable by construction, and proving that on every resume costs one
            # call and catches a control plane that changed its mind.
            "preview_hosts": standard_hostnames(sandbox, ports),
        }
    )


def verb_stop(daytona, request: dict) -> None:
    sandbox_id = require_sandbox_id(request)
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    if repobox_state(sandbox.state) in ("stopped", "archived"):
        result(
            {
                "sandbox_id": sandbox_id,
                "state": state_token(sandbox.state),
                "already_stopped": True,
            }
        )
        return
    try:
        sandbox.stop(timeout=int(request.get("timeout_s") or 0))
    except BaseException as exc:  # noqa: BLE001
        if looks_absent(exc):
            fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
        fail(f"stop failed: {type(exc).__name__}: {exc}")
    sandbox.refresh_data()
    result(
        {
            "sandbox_id": sandbox_id,
            "state": state_token(sandbox.state),
            "already_stopped": False,
        }
    )


def verb_delete(daytona, request: dict) -> None:
    """Delete, and report only what was observed.

    `delete()` defaults to `wait=False`: the request is accepted and the call
    returns. The reaper uses that for speed and must then **not** assert the
    sandbox is gone — it records `delete_requested` and lets the next pass
    observe the 404. Asserting absence from an accepted delete is the
    "failed to look is not an observed absence" inversion in reverse.
    """
    sandbox_id = require_sandbox_id(request)
    wait = bool(request.get("wait", False))
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        result(
            {
                "sandbox_id": sandbox_id,
                "delete_requested": False,
                "observed_absent": True,
                "already_gone": True,
            }
        )
        return
    try:
        sandbox.delete(timeout=int(request.get("timeout_s") or 0), wait=wait)
    except BaseException as exc:  # noqa: BLE001
        if not looks_absent(exc):
            fail(f"delete failed: {type(exc).__name__}: {exc}")
        result(
            {
                "sandbox_id": sandbox_id,
                "delete_requested": False,
                "observed_absent": True,
                "already_gone": True,
            }
        )
        return
    result(
        {
            "sandbox_id": sandbox_id,
            "delete_requested": True,
            # Only a bounded `wait=True` call has watched the sandbox leave.
            "observed_absent": wait,
            "already_gone": False,
        }
    )


def verb_recover(daytona, request: dict) -> None:
    """Find the sandbox an ambiguous `create` may have made, by its launch label.

    The gap this closes: `create` can fail after the control plane has already
    made the sandbox — a timeout, a dropped response, a sidecar killed between
    the call and the answer. The launcher keeps the reservation record for that
    case, but a reservation carries no `sandbox_id`, so the handle it keeps
    cannot reach the sandbox. With `auto_delete_interval` disabled, that sandbox
    is retained and billing and findable only in the dashboard.

    Two rules, both of them the same rule the delete verb obeys.

    **The listing is drained inside the `try`.** `Daytona.list()` is a
    generator: iterating it outside the guard turns a mid-iteration 502 into
    "the launch_id was not present", which is a failure to look wearing the
    costume of an observed absence. A raise anywhere in the walk reports
    `looked: false` and finds nothing.

    **`found: false` never means "no sandbox exists" unless `looked` is true.**
    The launcher may only adopt an id from a `found` answer, and may never
    conclude anything at all from a `looked: false` one.
    """
    launch_id = str(request.get("launch_id") or "").strip()
    if not launch_id:
        fail("recover requires the launch_id its reservation was labelled with")
    # Filtered server-side, not drained client-side. `Daytona.list()` with no
    # query walks every sandbox in the organization — every teammate's, every
    # environment's — to find one label, which is a page of API calls and a
    # rate limit this host would hit on behalf of a recovery that wants exactly
    # one row. The local comparison below stays: the server filter is an
    # optimization and the label match is the rule.
    from daytona import ListSandboxesQuery

    try:
        candidates = [
            sandbox
            for sandbox in daytona.list(ListSandboxesQuery(labels={"launch_id": launch_id}))
            if str(getattr(sandbox, "labels", {}).get("launch_id", "")) == launch_id
        ]
    except BaseException as exc:  # noqa: BLE001 - a failure to look is an answer
        result(
            {
                "looked": False,
                "found": False,
                "launch_id": launch_id,
                "note": f"the sandbox listing could not be read: {type(exc).__name__}",
            }
        )
        return
    if not candidates:
        result({"looked": True, "found": False, "launch_id": launch_id})
        return
    # One launch labels one sandbox. More than one means something outside
    # repobox reused the label, and adopting an arbitrary member of that set
    # into a record would point `stack down --delete` at a sandbox this launch
    # did not make. Report the ambiguity instead of resolving it.
    if len(candidates) > 1:
        result(
            {
                "looked": True,
                "found": False,
                "launch_id": launch_id,
                "note": f"{len(candidates)} sandboxes carry this launch label; none adopted",
            }
        )
        return
    sandbox = candidates[0]
    result(
        {
            "looked": True,
            "found": True,
            "launch_id": launch_id,
            "sandbox_id": str(sandbox.id),
            "sandbox_name": str(getattr(sandbox, "name", "") or sandbox.id),
            "state": state_token(sandbox.state),
            "repobox_state": repobox_state(sandbox.state),
        }
    )


def verb_poll(daytona, request: dict) -> None:
    sandbox_id = require_sandbox_id(request)
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    try:
        # `refresh_data()` is the poll; `refresh_activity()` is the keepalive
        # and stays opt-in, because an SDK poll does not count as activity and
        # a keepalive that happened as a side effect of a status read would
        # silently depend on whether anyone ran one. The readiness gate asks
        # for it explicitly -- it is the one caller that is *waiting* on a boot
        # long enough for `auto_stop_interval` to matter -- and every other
        # caller reaches for the `activity` verb.
        sandbox.refresh_data()
        if bool(request.get("keepalive", False)):
            sandbox.refresh_activity()
    except BaseException as exc:  # noqa: BLE001 - an unreadable poll is not a death
        if looks_absent(exc):
            fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
        fail(f"poll failed: {type(exc).__name__}: {exc}")
    result(
        {
            "sandbox_id": sandbox_id,
            "state": state_token(sandbox.state),
            "repobox_state": repobox_state(sandbox.state),
            "error_reason": getattr(sandbox, "error_reason", None),
            "recoverable": getattr(sandbox, "recoverable", None),
            "supervisor": supervisor_axis(
                sandbox, request.get("session_id"), request.get("command_id")
            ),
        }
    )


def verb_snapshot_resolve(daytona, request: dict) -> None:
    """Resolve a snapshot by exact name, or by the greatest name under a prefix.

    The drain happens inside the `try` because a listing that raises partway is
    a failure to *look*, and reporting that as "no such snapshot" would send an
    agent to rebuild a snapshot that already exists.

    `snapshot.list()` returns a `PaginatedSnapshots` — it is NOT the generator
    `Daytona.list()` (sandboxes) is, and an earlier version of this comment
    conflated the two. `getattr(listing, "items", listing)` therefore reads the
    page rather than defending against a generator. **It reads only the FIRST
    page**, which is the SDK's default; a prefix resolve against an account
    holding more snapshots than one page would miss the newer ones. Not fixed
    here because paging changes what `exact=False` means and wants its own
    increment, but it is a real bound and not a defensive idiom.
    """
    name = str(request.get("name") or "").strip()
    if not name:
        fail("snapshot_resolve requires a name")
    exact = bool(request.get("exact", True))
    try:
        listing = daytona.snapshot.list()
        snapshots = list(getattr(listing, "items", listing))
    except BaseException as exc:  # noqa: BLE001 - a failed listing classifies nothing
        fail(f"snapshot listing failed: {type(exc).__name__}: {exc}")
    matches = [
        snapshot
        for snapshot in snapshots
        if (str(getattr(snapshot, "name", "")) == name)
        or (not exact and str(getattr(snapshot, "name", "")).startswith(f"{name}-"))
    ]
    if not matches:
        result({"name": name, "found": False, "state": None, "id": None})
        return
    # Lexicographically greatest, which for the `-YYYYMMDD[-n]` tag convention
    # is the newest. Stated as the rule it is rather than as a date parse: a tag
    # that does not sort is a tag this cannot pick, and inventing a parse for
    # one would make the answer depend on a format nothing enforces.
    chosen = max(matches, key=lambda snapshot: str(getattr(snapshot, "name", "")))
    result(
        {
            "name": str(getattr(chosen, "name", "")),
            "found": True,
            "state": state_token(getattr(chosen, "state", "")),
            "id": str(getattr(chosen, "id", "") or ""),
        }
    )


def verb_activity(daytona, request: dict) -> None:
    """Bump the sandbox's last-activity clock.

    Its own verb on purpose. `refresh_activity()` is the documented keepalive
    for a stack that is all background processes, and the accounting is
    asymmetric: preview traffic and toolbox calls count as activity, plain SDK
    control-plane calls do **not**. A keepalive folded into `poll` would
    silently depend on whether a status read happened to run.
    """
    sandbox_id = require_sandbox_id(request)
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    try:
        sandbox.refresh_activity()
    except BaseException as exc:  # noqa: BLE001
        if looks_absent(exc):
            fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
        fail(f"refresh_activity failed: {type(exc).__name__}: {exc}")
    result({"sandbox_id": sandbox_id, "refreshed": True})


def resolve_organization_id(daytona) -> tuple:
    """(org id, source, note) under API-key auth.

    Measured: with an API key the SDK does not set `X-Daytona-Organization-ID`,
    and `list_organizations`, `get_organization` and `get_authenticated_user`
    all return 401. The one path that works is `get_current_api_key()` — and
    the id arrives in `additional_properties["organizationId"]`, because the
    generated `ApiKeyList` model has no `organization_id` field and reading the
    snake_case attribute silently yields `None`.
    """
    from_env = os.environ.get("DAYTONA_ORGANIZATION_ID", "").strip()
    if from_env:
        return from_env, "DAYTONA_ORGANIZATION_ID", None
    try:
        from daytona_api_client import ApiKeysApi

        current = ApiKeysApi(daytona._api_client).get_current_api_key()
    except BaseException as exc:  # noqa: BLE001 - any failure is "could not look"
        return None, "unresolved", f"{type(exc).__name__}: {exc}"
    org_id = (getattr(current, "additional_properties", None) or {}).get(
        "organizationId"
    ) or getattr(current, "organization_id", None)
    if org_id:
        return str(org_id), "get_current_api_key", None
    return None, "unresolved", "get_current_api_key carried no organization id"


def verb_quota(daytona, request: dict) -> None:
    """The raw region usage. The arithmetic and the refusal live in Rust.

    An unresolvable org id reports `regions: []` with a note and does **not**
    fail: an unreadable quota is a failure to look, and the rule that governs
    absence governs it too.
    """
    org_id, source, note = resolve_organization_id(daytona)
    if org_id is None:
        result({"regions": [], "org_id": None, "org_id_source": source, "note": note})
        return
    try:
        from daytona_api_client import OrganizationsApi

        overview = OrganizationsApi(daytona._api_client).get_organization_usage_overview(
            org_id
        )
    except BaseException as exc:  # noqa: BLE001
        result(
            {
                "regions": [],
                "org_id": org_id,
                "org_id_source": source,
                "note": f"usage overview unreadable: {type(exc).__name__}: {exc}",
            }
        )
        return
    fields = (
        "region_id",
        "sandbox_class",
        "total_cpu_quota",
        "current_cpu_usage",
        "total_memory_quota",
        "current_memory_usage",
        "total_disk_quota",
        "current_disk_usage",
        "max_cpu_per_sandbox",
        "max_memory_per_sandbox",
        "max_disk_per_sandbox",
        "max_disk_per_non_ephemeral_sandbox",
    )
    regions = []
    for region in getattr(overview, "region_usage", None) or []:
        # Copied straight through, `None` included. A null cap means "not
        # reported" and the caller compares it against the documented ceiling;
        # dropping the key here would make "not reported" indistinguishable
        # from "unlimited", which is the exact reading that let a 20 GiB build
        # reach the control plane and come back 400.
        row = {}
        for name in fields:
            value = getattr(region, name, None)
            row[name] = str(value) if name in ("region_id", "sandbox_class") and value else value
        regions.append(row)
    result(
        {
            "regions": regions,
            "org_id": org_id,
            "org_id_source": source,
            "note": None,
        }
    )

# The upload deadline, in seconds. Generous on purpose: the first boot sends
# ~46 MiB across three repositories and the measured throughput was ~40 MiB/s,
# but a developer on a hotel connection is not that host, and an upload that
# times out halfway leaves a truncated bundle the apply would then refuse.
UPLOAD_TIMEOUT_SECONDS = 1800
# The apply deadline, in seconds. `process.exec`'s SERVER-side default is 10 s
# (`execute_request.py:35`), which kills every real apply, so a timeout is
# always passed and never left to the default.
APPLY_TIMEOUT_SECONDS = 900


# The directory the supervisor's environment file is staged in, mode 0700 and
# root-owned. The file inside it is deleted by the boot command itself, the
# instant the shell has sourced it; the directory's mode is what protects it for
# the seconds in between, because `fs.upload_file` has no mode parameter and a
# separate `set_file_permissions` call is a second round trip after the bytes
# have already landed.
SUPERVISOR_ENV_DIR = "/tmp/repobox"


def supervisor_env_file(env: dict) -> str:
    """One `NAME=<shell-quoted>` line per variable, as a host temp file.

    This is the whole reason the supervisor's environment does not travel in
    argv. `SessionExecuteRequest` has exactly one field a caller can put
    anything in -- `command`, a `StrictStr` -- and no `env` anywhere in the
    toolbox wire models, so an `env NAME=value` prefix would write every
    WorkOS key and the session cookie password into a command string the
    toolbox stores and `get_session_command` reads back. A create-time
    `env_vars` map would cover a fresh sandbox and silently not cover a
    RESUMED one, because `env_vars` is create-time only and the SDK exposes no
    way to change it afterwards. A file covers both with one mechanism.
    """
    handle = tempfile.NamedTemporaryFile(
        "w", encoding="utf-8", suffix=".env", delete=False
    )
    os.chmod(handle.name, 0o600)
    with handle:
        for name in sorted(env):
            handle.write(f"{name}={shlex.quote(str(env[name]))}\n")
    return handle.name


def boot_command(env_path: str, workdir: str, script: str) -> str:
    """The one command string the boot session runs.

    `set -a` around the dot-source is what turns the file's assignments into
    exports without naming any of them twice. The `rm -f` is inside the same
    command and before the supervisor starts, so the plaintext copy lives for
    the length of one `.` and no longer -- and a crashed boot leaves nothing
    behind for the next `stack exec` to read.

    There is deliberately no `exec` before the script, for the reason
    `session_command` records: `exec` replaces the session's own persistent
    shell and the toolbox never observes the command completing.
    """
    quoted_env = shlex.quote(env_path)
    return (
        f"set -a && . {quoted_env} && set +a && rm -f {quoted_env} && "
        f"cd {shlex.quote(workdir)} && bash {shlex.quote(script)}"
    )


def verb_supervisor_start(daytona, request: dict) -> None:
    """Start `modal_neura_start.sh` in a named session this launch owns.

    The whole advantage of Daytona over Modal in one verb: on Modal the
    supervisor IS the sandbox entrypoint, so its death and the sandbox's are
    the same event and `start.sh` had to poll `/tmp/public-url` for a hostname
    that did not exist when it started. Here the sandbox comes up first, its
    preview hostnames are derivable before anything boots, and the supervisor
    runs as an async command in a session whose id repobox recorded -- which is
    what gives the readiness gate a supervisor axis to interleave.

    `run_async=True` is not an optimization. A synchronous
    `execute_session_command` would hold the proxy's read budget open for the
    whole boot and time out at a few minutes against a cold start that takes
    tens of them.
    """
    sandbox_id = require_sandbox_id(request)
    session_id = str(request.get("session_id") or "").strip()
    script = str(request.get("script") or "").strip()
    workdir = str(request.get("workdir") or EXEC_WORKDIR).strip()
    if not session_id or not script:
        fail("supervisor_start requires a session_id and a script path")
    env = load_secret_dict()
    if not env:
        fail(
            "supervisor_start was handed no environment; the supervisor would "
            "boot with no WorkOS credentials, no public URL and the default "
            "MinIO password"
        )
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")

    from daytona import SessionExecuteRequest

    remote_env = f"{SUPERVISOR_ENV_DIR}/{uuid.uuid4()}.env"
    local_env = supervisor_env_file(env)
    try:
        try:
            sandbox.process.exec(
                f"mkdir -p {shlex.quote(SUPERVISOR_ENV_DIR)} && "
                f"chmod 700 {shlex.quote(SUPERVISOR_ENV_DIR)}",
                timeout=60,
            )
            sandbox.fs.upload_file(local_env, remote_env, timeout=120)
        except BaseException as exc:  # noqa: BLE001 - classified, then reported
            if looks_absent(exc):
                fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
            fail(
                "supervisor_start could not stage the boot environment: "
                f"{type(exc).__name__}: {exc}"
            )
    finally:
        # The host copy dies with this call whatever happened, the same rule
        # `load_secret_dict` applies to the bundle it was read from.
        try:
            os.unlink(local_env)
        except OSError:
            pass

    # From here the plaintext bundle exists INSIDE the sandbox, and the only
    # thing that removes it is the boot command's own `rm -f`. Every failure
    # between the upload and that command running therefore has to remove it
    # here, or a sandbox that failed to boot keeps every WorkOS key and the
    # session cookie password on disk, readable by the next `stack exec` and
    # by the web terminal, for as long as the sandbox lives.
    def abandon_remote_env() -> None:
        try:
            sandbox.process.exec(f"rm -f {shlex.quote(remote_env)}", timeout=60)
        except BaseException:  # noqa: BLE001 - best effort; the report is the failure
            pass

    try:
        sandbox.process.create_session(session_id)
    except BaseException as exc:  # noqa: BLE001
        abandon_remote_env()
        if looks_absent(exc):
            fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
        fail(f"supervisor_start could not create session {session_id}: {type(exc).__name__}: {exc}")
    try:
        response = sandbox.process.execute_session_command(
            session_id,
            SessionExecuteRequest(
                command=boot_command(remote_env, workdir, script),
                run_async=True,
            ),
        )
    except BaseException as exc:  # noqa: BLE001
        close_session(sandbox, session_id)
        abandon_remote_env()
        fail(f"supervisor_start could not start the supervisor: {type(exc).__name__}: {exc}")
    command_id = getattr(response, "cmd_id", None) or getattr(response, "id", None)
    if not command_id:
        # Without a command id there is no supervisor axis at all: the gate
        # would poll a corpse's gateway for the whole budget. Refuse rather
        # than start a supervisor nothing can observe. `delete_session` kills
        # the command, so the boot's own `rm -f` may never have run.
        close_session(sandbox, session_id)
        abandon_remote_env()
        fail("supervisor_start started a command the toolbox gave no id for")
    result(
        {
            "sandbox_id": sandbox_id,
            "session_id": session_id,
            "command_id": str(command_id),
            "script": script,
            "workdir": workdir,
            # Names only. The values are the reason this verb exists.
            "env_var_names": sorted(env),
        }
    )


def verb_bundle_push(daytona, request: dict) -> None:
    """Stream one host file into the sandbox.

    Named for its one caller but deliberately general: the git bundle and the
    frontend `.npmrc` are the same operation. `.npmrc` needs a side channel at
    all because a bundle carries only committed content and `**/.npmrc` is in
    the shared ignore list — the same exclude-then-re-add two-step Modal's
    image bake does (`image.py:96-100`), mirrored here as one upload rather
    than reinvented.

    `local_path` is passed as a `str`, which selects the SDK's *streaming*
    overload (`_sync/filesystem.py:897`); the `bytes` overload reads the whole
    file into memory, which for a 46 MiB first boot is a cost with no purchase.

    `owner` is optional and is the second call this verb can make. It exists
    because `process.exec` runs as **root** while the sandbox's interactive
    user is `daytona`: the apply script chowns the tree it creates, but a file
    uploaded afterwards lands outside that chown and would be unreadable from
    the web terminal.
    """
    sandbox_id = require_sandbox_id(request)
    local_path = str(request.get("local_path") or "").strip()
    remote_path = str(request.get("remote_path") or "").strip()
    if not local_path or not remote_path:
        fail("bundle_push requires a non-empty local_path and remote_path")
    try:
        size = os.path.getsize(local_path)
    except OSError as exc:
        fail(f"bundle_push cannot read {local_path}: {exc}")
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    try:
        sandbox.fs.upload_file(
            local_path,
            remote_path,
            timeout=int(request.get("timeout_s") or UPLOAD_TIMEOUT_SECONDS),
        )
    except BaseException as exc:  # noqa: BLE001 - classified, then re-reported
        if looks_absent(exc):
            fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
        fail(f"bundle_push failed: {type(exc).__name__}: {exc}")
    owner = str(request.get("owner") or "").strip()
    if owner:
        try:
            sandbox.fs.set_file_permissions(remote_path, owner=owner, group=owner)
        except BaseException as exc:  # noqa: BLE001
            if looks_absent(exc):
                fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
            fail(f"bundle_push could not chown {remote_path}: {type(exc).__name__}: {exc}")
    result(
        {
            "sandbox_id": sandbox_id,
            "remote_path": remote_path,
            "bytes": size,
            "owner": owner or None,
        }
    )


def parse_head_marker(marker: str, output: str) -> tuple:
    """`(head, mode)` from the one line the apply script prints.

    `process.exec` interleaves stdout and stderr into a single `result` string
    with no separator (experiment 2; only *sessions* demultiplex), so the line
    is found by its marker rather than by position. The LAST match wins: a repo
    whose git output happens to contain the marker text cannot displace the
    line the script itself printed at the end.
    """
    head = mode = None
    for line in str(output or "").splitlines():
        fields = line.strip().split()
        if len(fields) >= 4 and fields[0].endswith(marker):
            head, mode = fields[2], fields[3]
    return head, mode


def verb_bundle_apply(daytona, request: dict) -> None:
    """Run each repository's apply script in the sandbox, in order.

    The script text is rendered **host-side** by `bundle::apply_script` and
    carried in the request, and so is the marker its output is parsed by. A
    second copy of either spelled here would be a second source of truth for
    the clone-versus-fetch semantics and for the exit code that drives the
    host's only recovery path.

    That exit code is the reason this verb reports rather than raises. A
    non-zero apply is a normal, recoverable answer — `64` means the sandbox
    lacks the thin bundle's prerequisite and the host's whole recovery is to
    rebuild standalone and retry once. Collapsing it into a sidecar failure
    would turn a 5 MiB retry into a failed launch.
    """
    sandbox_id = require_sandbox_id(request)
    repos = request.get("repos")
    if not isinstance(repos, list) or not repos:
        fail("bundle_apply requires a non-empty repos list")
    marker = str(request.get("marker") or "").strip()
    if not marker:
        fail("bundle_apply requires the marker its output is parsed by")
    timeout_s = int(request.get("timeout_s") or APPLY_TIMEOUT_SECONDS)
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    applied = []
    for entry in repos:
        if not isinstance(entry, dict):
            fail("every bundle_apply repo must be an object")
        name = str(entry.get("name") or "").strip()
        script = str(entry.get("script") or "")
        bundle = str(entry.get("bundle") or "").strip()
        dest = str(entry.get("dest") or "").strip()
        if not name or not script or not bundle or not dest:
            fail("every bundle_apply repo needs a name, script, bundle and dest")
        try:
            response = sandbox.process.exec(script, timeout=timeout_s)
        except BaseException as exc:  # noqa: BLE001
            if looks_absent(exc):
                fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
            fail(f"bundle_apply failed for {name}: {type(exc).__name__}: {exc}")
        exit_code = getattr(response, "exit_code", None)
        output = getattr(response, "result", "") or ""
        head, mode = parse_head_marker(marker, output)
        applied.append(
            {
                "name": name,
                "bundle": bundle,
                "dest": dest,
                # `None` rather than 0 when the field is absent: a missing exit
                # code is an unreadable answer, and reading it as success is
                # how a failed apply becomes a launch that claims to have
                # synced.
                "exit_code": None if exit_code is None else int(exit_code),
                "head": head,
                "mode": mode,
                "output": output,
            }
        )
        # Ordered, and stopped at the first repo that did not apply. The host
        # rebuilds and retries that one repo; carrying on would spend a second
        # and third upload before it ever saw the signal.
        if exit_code != 0:
            break
    result({"sandbox_id": sandbox_id, "applied": applied})


# --------------------------------------------------------------------------
# `dump_fetch`: the R2 dump, verified on the host, placed in the sandbox.
# --------------------------------------------------------------------------
#
# The credentials are read from **this process's** environment and never leave
# it: a sandbox that could reach the bucket itself would hold a bucket-scoped
# token with read *and* write over every tenant of a shared bucket
# (`docs/r2-convention.md`). Refusals travel as an `outcome` rather than
# through `fail()`, whose `kind` the shared transport throws away; `dump.rs`
# owns the catalog code, as it does for `snapshot_resolve`.

R2_ENV_NAMES = (
    "REPOBOX_R2_ACCOUNT_ID",
    "REPOBOX_R2_ENDPOINT",
    "REPOBOX_R2_BUCKET",
    "REPOBOX_R2_PREFIX",
    "REPOBOX_R2_ACCESS_KEY_ID",
    "REPOBOX_R2_SECRET_ACCESS_KEY",
)

# The in-sandbox supervisor diffs EVERY key in `meta.json` against the restored
# database, so a ninth — `sha256` is the one a producer reaches for — is a
# `FATAL: RLS fingerprint incomplete` after the restore has already run.
DUMP_GATE_KEYS = frozenset(
    {
        "policy_digest",
        "rls_flags_digest",
        "policy_count",
        "unprotected_org_id_tables",
        "unprotected_org_id_table_list",
        "rls_without_force_tables",
        "rls_without_force_table_list",
        "weak_tenant_policy_list",
    }
)

DUMP_OBJECT = "preprod.dump"
META_OBJECT = "preprod.dump.meta.json"
MANIFEST_OBJECT = "preprod.dump.manifest.json"
POINTER_OBJECT = "latest.json"
DUMP_CHUNK_BYTES = 1024 * 1024


class _DumpRefusal(Exception):
    """A named refusal, carried out of the read path to one report site."""

    def __init__(self, outcome: str, detail: str):
        super().__init__(detail)
        self.outcome = outcome
        self.detail = detail


def r2_settings() -> tuple:
    """The six keys, and the ones missing. Only the NAMES may be reported: a
    value in a diagnostic is a bucket-scoped credential in a transcript."""
    values = {name: os.environ.get(name, "").strip() for name in R2_ENV_NAMES}
    return values, [name for name in R2_ENV_NAMES if not values[name]]


def object_is_missing(exc: BaseException) -> bool:
    """A 404 from the object store, typed rather than string-matched."""
    response = getattr(exc, "response", None) or {}
    code = str((response.get("Error") or {}).get("Code") or "")
    status = (response.get("ResponseMetadata") or {}).get("HTTPStatusCode")
    return code in ("NoSuchKey", "NoSuchBucket", "NotFound", "404") or status == 404


def build_object_client(settings: dict):
    """An S3 client aimed at R2, explicit like the Daytona one. The endpoint is
    read rather than composed from the account id, which would make a future
    endpoint change a silent misroute."""
    try:
        import boto3
    except ImportError as exc:
        fail(f"boto3 unavailable: {exc}", kind="sdk_unavailable")
    return boto3.client(
        "s3",
        endpoint_url=settings["REPOBOX_R2_ENDPOINT"],
        aws_access_key_id=settings["REPOBOX_R2_ACCESS_KEY_ID"],
        aws_secret_access_key=settings["REPOBOX_R2_SECRET_ACCESS_KEY"],
        region_name="auto",
    )


def get_object_body(client, bucket: str, key: str):
    try:
        return client.get_object(Bucket=bucket, Key=key)["Body"]
    except BaseException as exc:  # noqa: BLE001 - classified, then reported
        if object_is_missing(exc):
            raise _DumpRefusal(
                "unavailable", f"the object `{key}` does not exist in the bucket"
            ) from exc
        # Type name only: a botocore message can quote the signed request.
        raise _DumpRefusal(
            "unavailable",
            f"the object `{key}` could not be read ({type(exc).__name__})",
        ) from exc


def get_object_json(client, bucket: str, key: str) -> dict:
    raw = get_object_body(client, bucket, key).read()
    try:
        loaded = json.loads(raw)
    except (TypeError, ValueError) as exc:
        raise _DumpRefusal(
            "unavailable", f"the object `{key}` is not valid JSON"
        ) from exc
    if not isinstance(loaded, dict):
        raise _DumpRefusal("unavailable", f"the object `{key}` is not a JSON object")
    return loaded


def download_dump(client, bucket: str, key: str, destination: str) -> tuple:
    """Stream the dump to a 0600 file, hashing as it lands. `(sha256, size)`.
    Streamed because the dump is the one artifact with no bound on its size,
    and hashed on the way in so nothing re-reads a file that could have moved."""
    body = get_object_body(client, bucket, key)
    digest = hashlib.sha256()
    size = 0
    handle = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(handle, "wb") as sink:
        while True:
            chunk = body.read(DUMP_CHUNK_BYTES)
            if not chunk:
                break
            sink.write(chunk)
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def require_text(payload: dict, field: str, key: str) -> str:
    value = payload.get(field)
    if not isinstance(value, str) or not value.strip():
        raise _DumpRefusal("unavailable", f"the object `{key}` carries no `{field}`")
    return value.strip()


def check_meta_keys(meta: dict, key: str) -> None:
    present = set(meta)
    extra = sorted(present - DUMP_GATE_KEYS)
    missing = sorted(DUMP_GATE_KEYS - present)
    if not extra and not missing:
        return
    parts = []
    if extra:
        parts.append(f"carries {len(extra)} the gate refuses: {', '.join(extra)}")
    if missing:
        parts.append(f"is missing {len(missing)}: {', '.join(missing)}")
    raise _DumpRefusal(
        "invalid",
        f"the object `{key}` must hold exactly the eight RLS gate keys but "
        + " and ".join(parts),
    )


def remote_sha256_and_size(sandbox, remote: str, timeout: int) -> tuple:
    """What the sandbox says is on its own disk, read with its own tools. A
    truncated upload restores cleanly and the RLS gate checks policy posture,
    not row counts, so a return value is not proof that the bytes landed."""
    quoted = shlex.quote(remote)
    response = sandbox.process.exec(
        f"sha256sum {quoted} && stat -c %s {quoted}", timeout=timeout
    )
    exit_code = getattr(response, "exit_code", None)
    output = str(getattr(response, "result", "") or "")
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    if exit_code not in (0, None) or len(lines) < 2:
        raise _DumpRefusal(
            "unavailable",
            f"the sandbox could not hash `{remote}` after the upload "
            f"(exit {exit_code})",
        )
    return lines[0].split()[0], lines[-1]


def verb_dump_fetch(daytona, request: dict) -> None:
    """Resolve `latest.json`, verify the dump, and place it in the sandbox."""
    sandbox_id = require_sandbox_id(request)
    source_env = str(request.get("source_env") or "preprod").strip() or "preprod"
    remote_dir = str(request.get("remote_dir") or "/workspace").strip().rstrip("/")
    remote_dir = remote_dir or "/"
    # Both budgets come from the request and have no default here: a second
    # copy in this file would be a second source of truth for how long a
    # billed sandbox may sit in an upload.
    upload_timeout = int(request.get("upload_timeout_s") or 0)
    verify_timeout = int(request.get("verify_timeout_s") or 0)
    if upload_timeout <= 0 or verify_timeout <= 0:
        fail("dump_fetch requires a positive upload_timeout_s and verify_timeout_s")

    settings, missing = r2_settings()
    if missing:
        result(
            {
                "outcome": "unsupported",
                "missing": missing,
                "detail": "this repo/env does not carry the six REPOBOX_R2_* keys; "
                f"{len(missing)} of them are absent from the environment repobox runs in",
            }
        )
        return

    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")

    bucket = settings["REPOBOX_R2_BUCKET"]
    prefix = settings["REPOBOX_R2_PREFIX"]
    if not prefix.endswith("/"):
        prefix = f"{prefix}/"
    client = build_object_client(settings)
    scratch = tempfile.mkdtemp(prefix="repobox-dump-")
    os.chmod(scratch, 0o700)
    local_dump = os.path.join(scratch, DUMP_OBJECT)
    local_meta = os.path.join(scratch, META_OBJECT)
    try:
        pointer_key = f"{prefix}dumps/{source_env}/{POINTER_OBJECT}"
        pointer = get_object_json(client, bucket, pointer_key)
        pointed = require_text(pointer, "path", pointer_key)
        expected_sha = require_text(pointer, "sha256", pointer_key)
        # Prefix-relative by the convention, but a producer that wrote a full
        # key is accepted rather than resolved to a key that cannot exist.
        base = pointed if pointed.startswith(prefix) else f"{prefix}{pointed.lstrip('/')}"
        base = base.rstrip("/")

        manifest_key = f"{base}/{MANIFEST_OBJECT}"
        manifest = get_object_json(client, bucket, manifest_key)
        manifest_sha = require_text(manifest, "sha256", manifest_key)
        if manifest_sha != expected_sha:
            raise _DumpRefusal(
                "unavailable",
                f"`{pointer_key}` and `{manifest_key}` name different dumps; the "
                "pointer was swapped without its directory, so neither describes "
                "a dump that can be trusted",
            )

        dump_key = f"{base}/{DUMP_OBJECT}"
        observed_sha, size_bytes = download_dump(client, bucket, dump_key, local_dump)
        if observed_sha != manifest_sha:
            # Rule 2: this hash is the only thing between a silent partial
            # dump and a sandbox that looks fine and is missing half its rows.
            raise _DumpRefusal(
                "unavailable",
                f"`{dump_key}` hashes to a different value than `{manifest_key}` "
                "records; do not fall back to an older directory",
            )

        meta_key = f"{base}/{META_OBJECT}"
        meta = get_object_json(client, bucket, meta_key)
        check_meta_keys(meta, meta_key)
        handle = os.open(local_meta, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(handle, "w", encoding="utf-8") as sink:
            json.dump(meta, sink, separators=(",", ":"), sort_keys=True)

        remote_dump = f"{remote_dir}/{DUMP_OBJECT}"
        remote_meta = f"{remote_dir}/{META_OBJECT}"
        try:
            sandbox.process.exec(
                f"mkdir -p {shlex.quote(remote_dir)}", timeout=verify_timeout
            )
            sandbox.fs.upload_file(local_dump, remote_dump, timeout=upload_timeout)
            sandbox.fs.upload_file(local_meta, remote_meta, timeout=upload_timeout)
        except BaseException as exc:  # noqa: BLE001
            if looks_absent(exc):
                fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
            raise _DumpRefusal(
                "unavailable",
                f"the dump could not be placed at `{remote_dir}` "
                f"({type(exc).__name__})",
            ) from exc

        landed_sha, landed_size = remote_sha256_and_size(
            sandbox, remote_dump, verify_timeout
        )
        if landed_sha != observed_sha or landed_size != str(size_bytes):
            raise _DumpRefusal(
                "unavailable",
                f"the copy at `{remote_dump}` does not match what was verified on "
                "the host; the upload was partial",
            )

        result(
            {
                "outcome": "fetched",
                "path": base,
                "sha256": observed_sha,
                "dumped_at": str(
                    manifest.get("dumped_at") or pointer.get("dumped_at") or ""
                ),
                "size_bytes": size_bytes,
                "source_env": source_env,
                "remote": [remote_dump, remote_meta],
                "meta_keys": sorted(meta),
            }
        )
    except _DumpRefusal as refusal:
        result({"outcome": refusal.outcome, "detail": refusal.detail})
    finally:
        # Production-adjacent tenant data: it outlives no path out of here.
        for path in (local_dump, local_meta):
            try:
                os.unlink(path)
            except OSError:
                pass
        try:
            os.rmdir(scratch)
        except OSError:
            pass


# --- E6: preview URLs -------------------------------------------------------
# Kept self-contained — one constant block, one helper, one verb — because the
# sidecar grows several verbs in parallel and a shared edit is a conflict.

# Daytona's own bounds on a signed preview URL, restated here as a second gate.
# The launcher validates `--expires` before it ever reaches this process; this
# check exists because the SDK's own default is 60 seconds and a request that
# arrived with a nonsense TTL must be refused by name rather than silently
# minted at whatever the server felt like.
PREVIEW_EXPIRES_MIN_SECONDS = 60
PREVIEW_EXPIRES_MAX_SECONDS = 86_400


def signed_preview(sandbox, port: int, expires_s: int) -> str:
    """One PORT-SCOPED signed URL, https and query-free.

    This — not `get_preview_link` — is what a person or an agent is handed.
    Measured 2026-09-20: the standard link's token is a 32-character
    **sandbox-wide** credential that also opens the web terminal on 22222, the
    toolbox API on 2280 and the recordings dashboard on 33333, so handing it
    out is handing out a root shell. The signed URL carries a 16-character
    token inside the hostname label instead, and the same token answers 401 on
    every other port.
    """
    try:
        signed = sandbox.create_signed_preview_url(int(port), int(expires_s))
    except BaseException as exc:  # noqa: BLE001 - reported, never swallowed
        fail(f"signing port {port} failed: {type(exc).__name__}: {exc}")
    # The SDK returns `SignedPortPreviewUrl`; a plain string is accepted too so
    # that a future SDK that simplifies the return type does not break this.
    raw = signed if isinstance(signed, str) else getattr(signed, "url", "")
    url = https_without_query(raw)
    if not url:
        fail(f"the signed preview URL for port {port} is not https without a query")
    return url


def verb_preview(daytona, request: dict) -> None:
    """Hostnames and signed URLs for the requested ports. Nothing persisted.

    Two different objects per port, with two different jobs:

    - `host` is the **standard** hostname `{port}-{sandboxId}.<proxy-domain>`,
      stable because the sandbox id is invariant. It carries no credential —
      the token `get_preview_link` returns alongside it is dropped here and
      never emitted — so on a private sandbox a bare fetch of it is a 401. It
      is the value a record stores and the value a build-time constant needs.
    - `signed_url` is minted per call, expires, and is bound to ONE port. It is
      the value a human opens.

    A sandbox that is not running mints nothing and says so: signing a port on
    a stopped sandbox produces a URL that fails in a browser with no
    diagnosis. The launcher turns the empty answer into
    `hosted_preview_unavailable`.
    """
    from datetime import datetime, timedelta, timezone

    sandbox_id = require_sandbox_id(request)
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    ports = [int(port) for port in (request.get("ports") or [])]
    if not ports:
        fail("preview requires at least one port")
    expires_s = int(request.get("expires_s") or 0)
    if not PREVIEW_EXPIRES_MIN_SECONDS <= expires_s <= PREVIEW_EXPIRES_MAX_SECONDS:
        fail(
            f"expires_s must be between {PREVIEW_EXPIRES_MIN_SECONDS} and "
            f"{PREVIEW_EXPIRES_MAX_SECONDS} seconds; got {expires_s}"
        )
    # Read off the sandbox, not echoed back from the request: `public` is
    # create-time and immutable, so the control plane's answer is the only one
    # that can be true, and a launcher that passed the wrong flag must be able
    # to read the real posture back.
    public = bool(getattr(sandbox, "public", False))
    phase = repobox_state(sandbox.state)
    if phase != "running":
        result(
            {
                "previews": [],
                "public": public,
                "state": state_token(sandbox.state),
                "repobox_state": phase,
            }
        )
        return
    hosts = standard_hostnames(sandbox, ports)
    expires_at = (
        datetime.now(timezone.utc).replace(microsecond=0)
        + timedelta(seconds=expires_s)
    ).isoformat().replace("+00:00", "Z")
    previews = [
        {
            "port": port,
            "host": hosts[str(port)],
            "signed_url": signed_preview(sandbox, port, expires_s),
            "expires_at": expires_at,
        }
        for port in ports
    ]
    result(
        {
            "previews": previews,
            "public": public,
            "state": state_token(sandbox.state),
            "repobox_state": phase,
        }
    )


# --- E8: the desktop --------------------------------------------------------
# Self-contained for the same reason the preview block is: several verbs land
# in this file in parallel.

# The port websockify listens on in our base image, measured 2026-09-20. It is
# a DEFAULT, never an assumption: it is used only after `ss` has shown
# something actually listening on it, and the rung that chose it is reported so
# a reader can tell a probe result from a documented constant.
DESKTOP_DEFAULT_NOVNC_PORT = 6080
# One exec carries both probes. `ss -ltnp` names the listening sockets and
# their processes; `ps` is the only way to read the X display back, because a
# display number is not a socket. `timeout` is mandatory — the server-side
# default is 10 seconds, which would kill a cold probe.
DESKTOP_PROBE_COMMAND = (
    "ss -ltnp 2>/dev/null || true; echo '--- ps ---'; "
    "ps -eo args 2>/dev/null | grep '[X]vfb' || true"
)


def desktop_probe(sandbox) -> tuple[dict, str | None]:
    """`{port: {"process", "ipv4"}}` for every listening socket, plus the display.

    Read out of the sandbox rather than assumed. The whole point of the
    listening check is that signing a preview URL for a port nothing answers on
    produces a link that fails in a browser with no diagnosis at all — which is
    indistinguishable, to the person holding it, from a broken sandbox.
    """
    try:
        response = sandbox.process.exec(DESKTOP_PROBE_COMMAND, timeout=60)
    except BaseException:  # noqa: BLE001 - an unreadable probe is not a verdict
        return {}, None
    text = str(getattr(response, "result", "") or "")
    sockets, display = {}, None
    for line in text.splitlines():
        if line.startswith("LISTEN"):
            fields = line.split()
            if len(fields) < 4:
                continue
            # `0.0.0.0:6080`, `*:22222` and `[::]:5901` all end in `:port`.
            local = fields[3]
            port = local.rsplit(":", 1)[-1]
            if not port.isdigit():
                continue
            process = line.split("users:", 1)[1].strip() if "users:" in line else ""
            # The bind family is recorded, not discarded. MEASURED: the managed
            # x11vnc binds 5901 on IPv4 and *also* leaves 5900 bound on IPv6
            # only. A reader that took the lowest x11vnc port would hand out
            # 5900, which nothing can reach over IPv4 — exactly the failure the
            # risk probe corrected the gap map on.
            entry = sockets.setdefault(int(port), {"process": process, "ipv4": False})
            entry["ipv4"] = entry["ipv4"] or not local.startswith("[::]")
            if process and not entry["process"]:
                entry["process"] = process
        elif display is None and "Xvfb" in line:
            for token in line.split():
                if token.startswith(":") and token[1:].split(".")[0].isdigit():
                    display = token
                    break
    return sockets, display


def desktop_novnc_port(computer_use, sockets: dict) -> tuple[int | None, str | None]:
    """The noVNC port and the rung that answered, or `(None, None)`.

    Three rungs, narrowest first, and every one of them ends in the same
    listening check:

    1. **logs** — websockify prints `Starting webserver and WebSockets proxy on
       port 6080` on startup. Authoritative when it parses AND that port is
       listening.
    2. **probe** — a listening socket whose process is `websockify` or
       `novnc`.
    3. **default** — 6080, and only when `ss` shows something on it.

    Nothing listening anywhere is `(None, None)`: the launcher refuses with
    `hosted_desktop_port_unknown` rather than signing 6080 on faith.
    """
    import re

    try:
        logs = computer_use.get_process_logs("novnc")
        text = str(getattr(logs, "logs", "") or logs or "")
    except BaseException:  # noqa: BLE001 - a log that will not read is not a verdict
        text = ""
    for match in reversed(re.findall(r"proxy on port (\d+)", text)):
        port = int(match)
        if port in sockets:
            return port, "logs"
    for port, entry in sorted(sockets.items()):
        lowered = entry["process"].lower()
        if entry["ipv4"] and ("websockify" in lowered or "novnc" in lowered):
            return port, "probe"
    if sockets.get(DESKTOP_DEFAULT_NOVNC_PORT, {}).get("ipv4"):
        return DESKTOP_DEFAULT_NOVNC_PORT, "default"
    return None, None


def verb_desktop(daytona, request: dict) -> None:
    """Start, inspect or stop the Daytona-native desktop.

    The desktop does not come from the supervisor: there is no Xvfb, x11vnc or
    noVNC anywhere in `modal_neura_start.sh`. It comes from the base image —
    which carries all four — driven through `computer_use`, whose four managed
    processes (`xvfb`, `xfce4`, `x11vnc`, `novnc`) each auto-restart.

    A `computer_use` call that fails is reported as `status: "unavailable"`
    with a reason rather than raised, so the launcher can answer with
    `hosted_desktop_unavailable` instead of a generic sidecar failure.
    """
    sandbox_id = require_sandbox_id(request)
    action = str(request.get("action") or "status").strip()
    if action not in ("start", "status", "stop"):
        fail(f"desktop action must be start, status or stop; got {action!r}")
    sandbox = get_sandbox(daytona, sandbox_id)
    if sandbox is None:
        fail(f"sandbox {sandbox_id} is gone", kind="sandbox_absent")
    if repobox_state(sandbox.state) != "running":
        result(
            {
                "status": "unavailable",
                "reason": f"the sandbox is {repobox_state(sandbox.state)}",
                "novnc_port": None,
                "desktop_port_source": None,
                "vnc_port": None,
                "display": None,
            }
        )
        return
    computer_use = getattr(sandbox, "computer_use", None)
    if computer_use is None:
        result(
            {
                "status": "unavailable",
                "reason": "this Daytona SDK exposes no computer_use surface",
                "novnc_port": None,
                "desktop_port_source": None,
                "vnc_port": None,
                "display": None,
            }
        )
        return
    try:
        if action == "start":
            computer_use.start()
        elif action == "stop":
            computer_use.stop()
        status = str(getattr(computer_use.get_status(), "status", "") or "unknown")
    except BaseException as exc:  # noqa: BLE001 - reported as a posture, not a crash
        result(
            {
                "status": "unavailable",
                "reason": f"{type(exc).__name__}: {exc}",
                "novnc_port": None,
                "desktop_port_source": None,
                "vnc_port": None,
                "display": None,
            }
        )
        return
    if action == "stop":
        result(
            {
                "status": status,
                "reason": None,
                "novnc_port": None,
                "desktop_port_source": None,
                "vnc_port": None,
                "display": None,
            }
        )
        return
    sockets, display = desktop_probe(sandbox)
    novnc_port, source = desktop_novnc_port(computer_use, sockets)
    # MEASURED: the managed x11vnc runs `-rfbport 5901`; 5900 exists only as an
    # IPv6 bind. Anything that hardcoded 5900 over IPv4 would fail to connect,
    # so the port is read rather than named.
    vnc_port = next(
        (
            port
            for port, entry in sorted(sockets.items())
            if entry["ipv4"] and "x11vnc" in entry["process"].lower()
        ),
        None,
    )
    result(
        {
            "status": status,
            "reason": None,
            "novnc_port": novnc_port,
            "desktop_port_source": source,
            "vnc_port": vnc_port,
            "display": display,
            "listening_ports": sorted(sockets),
        }
    )


VERBS = {
    "reserve": None,
    "create": verb_create,
    "start": verb_start,
    "stop": verb_stop,
    "delete": verb_delete,
    "poll": verb_poll,
    "recover": verb_recover,
    "snapshot_resolve": verb_snapshot_resolve,
    "activity": verb_activity,
    "bundle_push": verb_bundle_push,
    "bundle_apply": verb_bundle_apply,
    "supervisor_start": verb_supervisor_start,
    "quota": verb_quota,
    "dump_fetch": verb_dump_fetch,
    "preview": verb_preview,
    "desktop": verb_desktop,
    "exec": verb_exec,
    "logs": verb_logs,
}


def main() -> None:
    import importlib.util

    companion = os.path.join(os.path.dirname(os.path.abspath(__file__)), "browser_sidecar.py")
    spec = importlib.util.spec_from_file_location("repobox_browser_sidecar", companion)
    if spec is None or spec.loader is None:
        fail("the packaged browser transport is missing; reinstall repobox")
    browser = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(browser)
    VERBS.update(browser.make_verbs(get_sandbox=get_sandbox, repobox_state=repobox_state, result=result))
    if len(sys.argv) < 2:
        fail("sidecar verb required")
    verb = sys.argv[1]
    if verb not in VERBS:
        fail(f"unsupported sidecar verb: {verb}")
    request = read_request(verb)
    if verb == "reserve":
        # No network: `reserve` only composes the label set, so it must answer
        # on a host with no credential at all.
        verb_reserve(request)
        return
    VERBS[verb](build_client(), request)


if __name__ == "__main__":
    # Every uncaught exception becomes a structured failure line plus a full
    # traceback on stderr. Without this, a real Daytona failure reaches the
    # launcher as "no JSON on stdout", which it reads as a missing toolchain and
    # answers with an "install uv" remedy for an expired token.
    try:
        main()
    except SystemExit:
        sys.stdout.flush()
        os._exit(1)
    except BaseException as exc:  # noqa: BLE001 - report, then exit
        import traceback

        traceback.print_exc()
        emit(
            {
                "ok": False,
                "error": f"{sys.argv[1] if len(sys.argv) > 1 else 'sidecar'} failed: "
                f"{type(exc).__name__}: {exc}",
                "kind": "sidecar_failed",
            }
        )
        sys.stdout.flush()
        os._exit(1)
    # `Daytona()` has no `close()` and its event dispatcher runs on a
    # non-daemon thread, so returning from `main()` can hang the process after
    # the answer is already written. Flush, then leave.
    sys.stdout.flush()
    os._exit(0)
