"""Minimal fake of the `daytona` SDK, driven by DAYTONA_FAKE_* env vars.

Eight assertions are baked into the fake itself rather than left to a call
site, because a call site can forget. Each one reproduces a behaviour measured
against the live API on 2026-09-19:

1. `process.exec` refuses a missing `timeout` (the server default is 10s);
2. `create_snapshot` requires `timeout=0` (the 60s default is too short);
3. `create_snapshot` requires a `stopped` sandbox (container snapshots are cold-only);
4. `delete` records its `wait` flag;
5. `Daytona()` refuses an implicit config, so a stray `.env` in the cwd cannot
   redirect which account is used;
6. `.env` never reflects `update_env` — the DTO carries create-time env only;
7. `list()` is a generator and raises mid-iteration under DAYTONA_FAKE_LIST_FAIL_AT;
8. the org id is reachable only through `additional_properties["organizationId"]`
   (see the sibling `daytona_api_client` package);
9. `process.exec` answers with an `exit_code` plus a single interleaved
   `result` string and no `.stdout`/`.stderr` — only sessions demultiplex.
"""
from __future__ import annotations

import hashlib
import json
import os
import shlex


def _log(entry) -> None:
    path = os.environ.get("DAYTONA_FAKE_CALL_LOG")
    if not path:
        return
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(entry) + "\n")


def _exec_script() -> list:
    """The queued `(exit_code, result)` answers, one consumed per `exec`.

    DAYTONA_FAKE_EXEC is `code:head:mode` per call, comma-separated; a call
    past the end of the queue succeeds with a marker line naming
    DAYTONA_FAKE_EXEC_HEAD. The queue is a FILE rather than process state
    because the sidecar is one short-lived process per verb, so an in-memory
    counter would reset between the push and the apply — and because the
    missing-prerequisite fallback is precisely "the first apply fails and the
    second one, in a LATER process, must not".
    """
    raw = os.environ.get("DAYTONA_FAKE_EXEC", "")
    return [entry for entry in raw.split(",") if entry]


def _exec_response(command):
    marker = os.environ.get("DAYTONA_FAKE_MARKER", "repobox-bundle-head")
    if os.environ.get("DAYTONA_FAKE_EXEC_EXIT_ABSENT") == "1":
        # MEASURED shape: `exit_code` falls back to
        # `additional_properties["code"]` and can end up None. It must never be
        # read as zero.
        return _ExecResponse(None, "")
    cursor_path = os.environ.get("DAYTONA_FAKE_EXEC_CURSOR")
    index = 0
    if cursor_path:
        try:
            with open(cursor_path, encoding="utf-8") as handle:
                index = int(handle.read().strip() or 0)
        except (OSError, ValueError):
            index = 0
        with open(cursor_path, "w", encoding="utf-8") as handle:
            handle.write(str(index + 1))
    script = _exec_script()
    if index < len(script):
        code, _, rest = script[index].partition(":")
        head, _, mode = rest.partition(":")
        code = int(code)
    else:
        code = 0
        head = os.environ.get("DAYTONA_FAKE_EXEC_HEAD", "deadbeef")
        mode = os.environ.get("DAYTONA_FAKE_EXEC_MODE", "clone")
    if code != 0:
        # A failing apply prints its git diagnosis and no marker line, which is
        # what makes "the host must not read a head from a failed apply"
        # testable.
        return _ExecResponse(code, "fatal: Repository lacks these prerequisite commits\n")
    return _ExecResponse(code, f"Cloning into 'x'...\n{marker} repo {head} {mode}\n")


class DaytonaError(Exception):
    def __init__(self, message, status_code=None, code=None, source=None):
        super().__init__(message)
        self.status_code = status_code
        self.code = code
        self.source = source


class DaytonaNotFoundError(DaytonaError):
    pass


class DaytonaGoneError(DaytonaError):
    pass


class DaytonaSessionEndedError(DaytonaGoneError):
    pass


class SandboxState:
    # The states repobox collapses, spelled as the SDK spells them. There is
    # deliberately NO PAUSED: pause is unreachable for container sandboxes, and
    # a fake that offers it invites a branch that can never run in production.
    STARTED = "started"
    STOPPED = "stopped"
    ARCHIVED = "archived"
    ERROR = "error"
    CREATING = "creating"
    DESTROYING = "destroying"


class SnapshotState:
    ACTIVE = "active"
    INACTIVE = "inactive"


class CreateSandboxFromSnapshotParams:
    def __init__(self, **kwargs):
        assert "resources" not in kwargs, (
            "Resources is silently ignored on the from-snapshot path; shape "
            "belongs to the snapshot"
        )
        assert "os_user" not in kwargs, "the certified supervisor needs root"
        assert "auto_pause_interval" not in kwargs, (
            "pause is unsupported for container sandboxes"
        )
        self.kwargs = kwargs


class ListSandboxesQuery:
    def __init__(self, labels=None):
        self.labels = labels or {}


class SessionExecuteRequest:
    def __init__(self, command=None, run_async=False, **kwargs):
        assert isinstance(command, str) and command, (
            "the toolbox wire model spells a command as one string; argv must "
            "already have been flattened by shlex.join"
        )
        self.command = command
        self.run_async = run_async
        self.kwargs = kwargs


class _SessionExecuteResponse:
    def __init__(self, cmd_id, output=None, exit_code=None):
        self.cmd_id = cmd_id
        self.output = output
        self.exit_code = exit_code


class _PreviewLink:
    def __init__(self, port, sandbox_id):
        # MEASURED: `{port}-{sandboxId}.<proxy-domain>`, stable across
        # stop/start because the sandbox id is invariant. The token is a
        # SEPARATE attribute and is not in the url; it rotates on every resume.
        self.url = f"https://{port}-{sandbox_id}.daytonaproxy01.net"
        self.token = os.environ.get("DAYTONA_FAKE_TOKEN", "tok-rotating")


# What the sandbox's disk holds, as `{remote path: (sha256, size)}`. An
# in-memory filesystem rather than a bare call log, because `dump_fetch` proves
# its upload by hashing the file **in the sandbox** and a fake that only
# recorded the call would let a truncated upload pass the very check that
# exists to catch one.
_SANDBOX_FILES: dict = {}


class _SignedPreviewUrl:
    def __init__(self, port, sandbox_id):
        self.sandbox_id = sandbox_id
        self.port = port
        self.token = os.environ.get("DAYTONA_FAKE_SIGNED_TOKEN", "keqlywzv2o75uzyl")
        self.url = f"https://{port}-{self.token}.daytonaproxy01.net"


class _Fs:
    def upload_file(self, local, remote, timeout=30 * 60):
        assert timeout is not None, "an unbounded upload can outlive the launch"
        with open(local, "rb") as handle:
            body = handle.read()
        # DAYTONA_FAKE_UPLOAD_TRUNCATE drops the tail of every upload, which is
        # the silent partial that restores cleanly and passes the RLS gate.
        drop = int(os.environ.get("DAYTONA_FAKE_UPLOAD_TRUNCATE", "0"))
        if drop:
            body = body[:-drop] if drop < len(body) else b""
        _SANDBOX_FILES[str(remote)] = (
            hashlib.sha256(body).hexdigest(),
            len(body),
        )
        # Both paths and the UPLOADED length. The local path, because the
        # streaming overload takes one and a log that showed only the
        # destination could not tell a bundle from an empty file. The length as
        # it arrived rather than as it was on disk, because a truncated upload
        # is the failure the dump fetch hashes in-sandbox to catch.
        _log(["upload", str(local), str(remote), len(body), timeout])
        # DAYTONA_FAKE_UPLOAD_ECHO records the bytes as text, which is how the
        # supervisor-boot test proves the environment travelled in the FILE and
        # not in the command string the toolbox stores.
        if os.environ.get("DAYTONA_FAKE_UPLOAD_ECHO") == "1":
            _log(["upload_body", str(remote), body.decode("utf-8", "replace")])

    def set_file_permissions(self, path, mode=None, owner=None, group=None):
        _log(["set_file_permissions", str(path), mode, owner, group])


class _SessionCommand:
    def __init__(self, exit_code):
        self.exit_code = exit_code


class _ExecResponse:
    # `process.exec` interleaves stdout and stderr into ONE `result` string with
    # no separator; only sessions demultiplex. The fake carries the same shape
    # so a caller that reached for `.stdout` fails here rather than in
    # production.
    def __init__(self, exit_code, result):
        self.exit_code = exit_code
        self.result = result
        self.artifacts = None


# MEASURED 2026-09-20 on the repobox base image with the desktop running. The
# spacing, the three bind spellings (`0.0.0.0:`, `*:`, `[::]:`) and the
# `users:((...))` column are all reproduced, because a parser tested against a
# tidier table than `ss` really prints is a parser that has not been tested.
FAKE_SS_DESKTOP = """State  Recv-Q Send-Q Local Address:Port  Peer Address:PortProcess
LISTEN 0      100          0.0.0.0:6080       0.0.0.0:*    users:(("websockify",pid=1002,fd=3))
LISTEN 0      32           0.0.0.0:5901       0.0.0.0:*    users:(("x11vnc",pid=991,fd=8))
LISTEN 0      4096               *:22222            *:*    users:(("daytona",pid=1,fd=13))
LISTEN 0      4096               *:2280             *:*    users:(("daytona",pid=1,fd=29))
LISTEN 0      32              [::]:5901          [::]:*    users:(("x11vnc",pid=991,fd=10))
LISTEN 0      32              [::]:5900          [::]:*    users:(("x11vnc",pid=991,fd=9))
--- ps ---
Xvfb :0 -screen 0 1440x900x24
"""

# The same probe on a sandbox whose desktop never bound anything. The reserved
# Daytona ports are still there, which is exactly the trap: "something is
# listening" is not "the desktop is listening".
FAKE_SS_BARE = """State  Recv-Q Send-Q Local Address:Port  Peer Address:PortProcess
LISTEN 0      4096               *:22222            *:*    users:(("daytona",pid=1,fd=13))
LISTEN 0      4096               *:2280             *:*    users:(("daytona",pid=1,fd=29))
--- ps ---
"""


class _ComputerUse:
    """Daytona's own desktop, not the supervisor's.

    `DAYTONA_FAKE_DESKTOP` selects the posture: `active` (the default),
    `inactive`, `bare` (active but nothing bound), or `fail` (computer_use
    refuses, which must become `hosted_desktop_unavailable` rather than a
    generic sidecar failure).
    """

    def __init__(self):
        self.mode = os.environ.get("DAYTONA_FAKE_DESKTOP", "active")

    def _guard(self):
        if self.mode == "fail":
            raise DaytonaError("computer use is unavailable", status_code=500)

    def start(self):
        self._guard()
        _log(["computer_use.start"])
        return {"message": "Computer use processes started successfully"}

    def stop(self):
        self._guard()
        _log(["computer_use.stop"])
        return {"message": "stopped"}

    def get_status(self):
        self._guard()
        _log(["computer_use.get_status"])
        status = "inactive" if self.mode == "inactive" else "active"
        return type("_Status", (), {"status": status})()

    def get_process_logs(self, name):
        _log(["computer_use.get_process_logs", name])
        if os.environ.get("DAYTONA_FAKE_DESKTOP_LOGS") == "unreadable":
            raise DaytonaError("no logs", status_code=404)
        # MEASURED: websockify prints its listen port on startup, twice over
        # after an auto-restart, so the parser has to take the LAST one.
        return type(
            "_Logs",
            (),
            {
                "logs": (
                    "Warning: could not find self.pem\n"
                    # The port from BEFORE the auto-restart, deliberately one
                    # nothing is listening on: a parser that took the first
                    # match instead of the last would sign a dead port.
                    "Starting webserver and WebSockets proxy on port 6079\n"
                    "Terminating WebSockets proxy (1243)\n"
                    "Starting webserver and WebSockets proxy on port "
                    + os.environ.get("DAYTONA_FAKE_NOVNC_LOG_PORT", "6080")
                    + "\n"
                )
            },
        )()

# MEASURED 2026-09-19: a session's raw `output` multiplexes both streams and
# each LINE carries a three-byte prefix naming the stream it came from. A fake
# that concatenated the two streams instead would let a demultiplexer that
# never looks at a marker pass.
STDOUT_MARKER = "\x01\x01\x01"
STDERR_MARKER = "\x02\x02\x02"


def _scripted_streams():
    """`(stdout_lines, stderr_lines)` for the scripted session command."""
    out = os.environ.get("DAYTONA_FAKE_EXEC_STDOUT")
    err = os.environ.get("DAYTONA_FAKE_EXEC_STDERR")
    out = out.split("|") if out else []
    err = err.split("|") if err else []
    if os.environ.get("DAYTONA_FAKE_EXEC_LONG") == "1":
        out = ["y" * 60000]
    return out, err


class _Process:
    def __init__(self):
        self._sessions = {}

    def exec(self, command, cwd=None, env=None, timeout=None):
        assert timeout is not None, "server default is 10s; always pass timeout"
        _log(["exec", command, cwd, timeout])
        if command.startswith("sha256sum "):
            # `sha256sum <p> && stat -c %s <p>` answered off the in-memory
            # filesystem, so the host's verification is a real comparison.
            path = shlex.split(command)[1]
            known = _SANDBOX_FILES.get(path)
            if known is None:
                return _ExecResponse(1, f"sha256sum: {path}: No such file")
            return _ExecResponse(0, f"{known[0]}  {path}\n{known[1]}\n")
        if "ss -ltnp" in command:
            mode = os.environ.get("DAYTONA_FAKE_DESKTOP", "active")
            return _ExecResponse(
                0, FAKE_SS_BARE if mode == "bare" else FAKE_SS_DESKTOP
            )
        return _exec_response(command)

    def create_session(self, sid):
        _log(["create_session", sid])
        self._sessions[sid] = {}

    def delete_session(self, sid):
        _log(["delete_session", sid])
        if sid not in self._sessions:
            raise DaytonaSessionEndedError("session already ended", status_code=410)
        self._sessions.pop(sid)

    def list_sessions(self):
        return []

    def execute_session_command(self, sid, request, timeout=None):
        assert sid in self._sessions, "a command must run in a session that exists"
        _log(["execute_session_command", sid, request.command, request.run_async, timeout])
        if os.environ.get("DAYTONA_FAKE_EXEC_FAIL") == "1":
            raise DaytonaError("upstream", status_code=502)
        out, err = _scripted_streams()
        cmd_id = "cmd-1"
        self._sessions[sid][cmd_id] = (out, err)
        if request.run_async:
            # MEASURED: `exit_code` is populated only for a synchronous run.
            return _SessionExecuteResponse(cmd_id)
        if os.environ.get("DAYTONA_FAKE_EXEC_NO_OUTPUT") == "1":
            return _SessionExecuteResponse(cmd_id, output=None)
        multiplexed = "".join(
            [STDOUT_MARKER + line + "\n" for line in out]
            + [STDERR_MARKER + line + "\n" for line in err]
        )
        return _SessionExecuteResponse(cmd_id, output=multiplexed)

    async def get_session_command_logs_async(self, sid, cmd_id, on_stdout, on_stderr):
        # FOUR arguments, not three: calling this with one handler raises on the
        # real SDK, and it is a coroutine even on the synchronous client.
        _log(["get_session_command_logs_async", sid, cmd_id])
        if os.environ.get("DAYTONA_FAKE_LOGS_BREAK") == "1":
            # The stream dies mid-command. For `exec` this is the only way
            # output can be lost now that it streams, and losing it silently
            # is what `output_truncated` exists to prevent.
            raise DaytonaError("log stream broke", status_code=502)
        out, err = self._sessions.get(sid, {}).get(cmd_id, ([], []))
        for line in out:
            if sid not in self._sessions:
                # The follow was cancelled by `delete_session`, which is
                # MEASURED to kill the running command.
                return
            on_stdout(line + "\n")
        for line in err:
            on_stderr(line + "\n")
        if os.environ.get("DAYTONA_FAKE_LOGS_HANG") == "1":
            # A follow that never ends on its own, so the only way out is the
            # host closing stdin.
            import asyncio

            while sid in self._sessions:
                await asyncio.sleep(0.05)

    def get_session_command(self, sid, cmd_id):
        mode = os.environ.get("DAYTONA_FAKE_SUPERVISOR", "running")
        _log(["get_session_command", sid, cmd_id])
        if mode == "raise":
            raise DaytonaError("session gone", status_code=410)
        if mode == "no_status":
            # The attribute exists on the model and is None while the command
            # runs, so "no status" here means the object cannot answer at all.
            return object()
        if mode == "running":
            return _SessionCommand(None)
        return _SessionCommand(int(mode))


class Sandbox:
    def __init__(self, sandbox_id, name=None, state=None, env=None, labels=None):
        self.id = sandbox_id
        self.labels = labels or {}
        self.name = name or sandbox_id
        self.state = state or os.environ.get("DAYTONA_FAKE_STATE", SandboxState.STARTED)
        # Read-only on the real DTO: `public` is a CREATE parameter and there
        # is no `set_public`, so the fake exposes it the same way — settable at
        # construction, never afterwards.
        self.public = os.environ.get("DAYTONA_FAKE_PUBLIC") == "1"
        self.error_reason = os.environ.get("DAYTONA_FAKE_ERROR_REASON") or None
        self.recoverable = os.environ.get("DAYTONA_FAKE_RECOVERABLE") == "1" or None
        self._create_env = dict(env or {})
        self.fs = _Fs()
        self.process = _Process()
        self.computer_use = _ComputerUse()

    @property
    def env(self):
        # MEASURED: the DTO carries CREATE-TIME env and ignores update_env.
        return dict(self._create_env)

    def update_env(self, mapping):
        # Deliberately NOT reflected in `.env`: a test asserting a rotated value
        # came back from the DTO must fail.
        _log(["update_env", sorted(mapping)])

    def refresh_data(self, request_timeout=None):
        _log(["refresh_data", self.id])
        self.state = os.environ.get("DAYTONA_FAKE_STATE_AFTER", self.state)

    def start(self, timeout=60):
        _log(["start", self.id, timeout])
        self.state = SandboxState.STARTED

    def stop(self, timeout=60, force=False):
        _log(["stop", self.id, timeout])
        self.state = SandboxState.STOPPED

    def delete(self, timeout=60, wait=False):
        _log(["delete", self.id, wait])

    def refresh_activity(self, request_timeout=None):
        _log(["refresh_activity", self.id])

    def create_snapshot(self, name, timeout=60):
        assert timeout == 0, "the 60s default is too short for a snapshot build"
        assert self.state == SandboxState.STOPPED, (
            "container snapshots are cold-only and require a stopped sandbox"
        )
        _log(["create_snapshot", name])

    def get_preview_link(self, port):
        _log(["get_preview_link", self.id, port])
        return _PreviewLink(port, self.id)

    def create_signed_preview_url(self, port, expires_in_seconds=None):
        # MEASURED 2026-09-20: a `SignedPortPreviewUrl`, not a string, whose
        # `url` is `https://{port}-{token}.<proxy-domain>` with a SIXTEEN
        # character token in the host label. The shape matters to more than
        # this fake: the redactor tells a signed URL from a standard one by the
        # label's alphabet and length, so a fake that returned an unrealistic
        # token would let a leak-shaped string pass a green test suite.
        assert expires_in_seconds is not None, (
            "the server default is 60s; always pass the TTL explicitly"
        )
        _log(["create_signed_preview_url", self.id, port, expires_in_seconds])
        return _SignedPreviewUrl(port, self.id)


class _Snapshot:
    def __init__(self, name, state):
        self.name = name
        self.state = state
        self.id = f"snap-{name}"


class _SnapshotService:
    def list(self):
        if os.environ.get("DAYTONA_FAKE_SNAPSHOT_LIST_FAIL") == "1":
            raise DaytonaError("upstream", status_code=502)
        raw = os.environ.get(
            "DAYTONA_FAKE_SNAPSHOTS", "neura-base-20260919-2:active"
        )
        for entry in filter(None, raw.split(",")):
            name, _, state = entry.partition(":")
            yield _Snapshot(name, state or SnapshotState.ACTIVE)


class DaytonaConfig:
    def __init__(
        self,
        api_key=None,
        api_url=None,
        target=None,
        organization_id=None,
        connection_pool_maxsize=None,
    ):
        self.api_key = api_key
        self.api_url = api_url
        self.target = target
        self.organization_id = organization_id
        self.connection_pool_maxsize = connection_pool_maxsize


class Daytona:
    def __init__(self, config=None):
        assert config is not None and config.api_key, (
            "config must be explicit; a .env in the cwd must not decide which "
            "account repobox launches into"
        )
        self._api_client = object()
        self._config = config
        self.snapshot = _SnapshotService()

    def create(self, params, timeout=60, on_snapshot_create_logs=None):
        kwargs = params.kwargs
        _log(["create", kwargs])
        if os.environ.get("DAYTONA_FAKE_CREATE_FAIL") == "1":
            raise DaytonaError("quota", status_code=400)
        # The labels the create was given are stamped on the sandbox, which is
        # what makes `recover` testable at all: a recovery that cannot find what
        # a create made is the bug, not the test.
        assert kwargs.get("labels", {}).get("launch_id"), (
            "every create must carry a launch_id label; it is the only label "
            "that identifies ONE launch, and recovery is keyed on it"
        )
        return Sandbox(
            os.environ.get("DAYTONA_FAKE_SANDBOX_ID", "sb-fake"),
            name=kwargs.get("name"),
            state=os.environ.get("DAYTONA_FAKE_STATE", SandboxState.STARTED),
            env=kwargs.get("env_vars") or {},
            labels=kwargs.get("labels") or {},
        )

    def get(self, sandbox_id):
        _log(["get", sandbox_id])
        if os.environ.get("DAYTONA_FAKE_ABSENT") == "1":
            raise DaytonaNotFoundError("no such sandbox", status_code=404)
        if os.environ.get("DAYTONA_FAKE_5XX") == "1":
            raise DaytonaError("upstream", status_code=502)
        return Sandbox(sandbox_id)

    def list(self, query=None):
        # The server-side filter, modelled: a `recover` that drains every
        # sandbox in the organization to find one label is the risk this
        # parameter closes, and a fake that ignored `query` would let the
        # unfiltered call keep passing.
        _log(["list", (query.labels if query is not None else None)])
        # A GENERATOR. `id in list(...)` outside a try converts a mid-iteration
        # failure into a proof of absence, which is the inversion this shape
        # exists to make testable.
        fail_at = os.environ.get("DAYTONA_FAKE_LIST_FAIL_AT")
        fail_at = int(fail_at) if fail_at else None
        ids = [
            entry
            for entry in os.environ.get("DAYTONA_FAKE_SANDBOXES", "").split(",")
            if entry
        ]
        for index, entry in enumerate(ids):
            if fail_at is not None and index == fail_at:
                raise DaytonaError("upstream", status_code=502)
            # `id` or `id=launch_id`, so a listing can carry the one label
            # recovery is keyed on without a second environment variable.
            sandbox_id, _, launch_id = entry.partition("=")
            labels = {"launch_id": launch_id} if launch_id else {}
            if query is not None and any(
                labels.get(name) != value for name, value in query.labels.items()
            ):
                continue
            yield Sandbox(sandbox_id, labels=labels)
