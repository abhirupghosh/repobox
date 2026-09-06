"""Modal sidecar. Tokens come from env, never argv or stdin."""
from __future__ import annotations

import collections
import json
import os
import sys
import threading
import time
from pathlib import Path

_EMIT_LOCK = threading.Lock()


def emit(payload: dict) -> None:
    # `logs` pumps stdout and stderr from two threads, so serialize the writes:
    # a half-written JSONL line is a parse failure the launcher reads as a
    # missing toolchain.
    line = json.dumps(payload, separators=(",", ":"))
    with _EMIT_LOCK:
        print(line, flush=True)


# What an SDK error looks like when it means "there is no such sandbox" rather
# than "the question could not be asked". One definition, because the terminate
# verb and the recovery ladder must never disagree about what counts as absence:
# one of them concluding "gone" where the other concludes "unknown" is how a
# live sandbox loses the record that is its only handle.
ABSENT_MARKERS = ("not found", "notexist", "no such")


def looks_absent(exc: Exception) -> bool:
    message = str(exc).lower()
    return any(marker in message for marker in ABSENT_MARKERS)


def fail(message: str, kind: str = "sidecar_failed") -> None:
    # `kind` is the launcher's discriminator between "the toolchain is missing"
    # and "the SDK ran and the operation failed". Absence of any JSON line at
    # all is what the launcher reads as a missing toolchain, so every in-script
    # failure must go through here.
    emit({"ok": False, "error": message, "kind": kind})
    raise SystemExit(1)


DENY_EXACT = {
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_ID",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET",
    "INFISICAL_CLIENT_ID",
    "INFISICAL_CLIENT_SECRET",
    "INFISICAL_TOKEN",
    "XATA_ORG_API_KEY",
}

try:
    from allowlist import SUPERVISOR_CONTROL
except ImportError:
    SUPERVISOR_CONTROL = {
        "DEV_LOGIN_ENABLED",
        "DEV_LOGIN_SECRET",
        "MINIO_ROOT_PASSWORD",
        "MINIO_ROOT_USER",
        "NEURA_MODAL_DB",
        "NEURA_SANDBOX_DATA_MODE",
        "NEURA_SANDBOX_STACK",
    }

try:
    from allowlist import SECRET_ALLOWLIST
except ImportError:
    SECRET_ALLOWLIST = {
        "WORKOS_API_KEY",
        "WORKOS_CLIENT_ID",
        "WORKOS_WEBHOOK_SECRET",
        "WORKOS_SSO_REDIRECT_URI",
        "WORKOS_SSO_PROVIDERS",
        "SESSION_COOKIE_PASSWORD",
        "INVITATION_TOKEN_HMAC_KEY",
        "SEED_TOKEN_HMAC_KEY",
        "BILLING_DEK_MASTER_KEY",
        "SALESFORCE_OAUTH_STATE_HMAC_KEY",
        "WORKOS_COOKIE_NAME",
        "WORKOS_COOKIE_PASSWORD",
        "NEXT_PUBLIC_WORKOS_REDIRECT_URI",
        "PEPPER_API_URL",
        "NEURA_API_BASE_URL",
        "DEV_LOGIN_EMAIL",
        "DEV_LOGIN_PASSWORD",
        "E2E_TEST_EMAIL",
        "E2E_TEST_PASSWORD",
        "E2E_TEST_ORG_ID",
        "HARNESS_REPO_TOKEN",
        "GITHUB_TOKEN",
        "NPM_TOKEN",
    }


def accepted_from_dict(name: str) -> bool:
    if name in DENY_EXACT or name.startswith("RAILWAY_"):
        return False
    return (
        name == "DATABASE_URL"
        or name in SECRET_ALLOWLIST
        or name in SUPERVISOR_CONTROL
    )


def load_secret_dict() -> dict[str, str]:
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


def https_without_query(url: str) -> str:
    cleaned = url.split("?", 1)[0].split("#", 1)[0].strip()
    if not cleaned.startswith("https://"):
        fail("hosted tunnel is not https without query")
    return cleaned


def load_build_image():
    here = str(Path(__file__).resolve().parent)
    if here not in sys.path:
        sys.path.insert(0, here)
    from image import build_image

    return build_image


def wait_and_write_public_urls(sandbox) -> tuple[str, str]:
    gateway = ""
    minio = ""
    for _ in range(120):
        tunnels = sandbox.tunnels()
        if tunnels.get(8080):
            gateway = https_without_query(tunnels[8080].url)
        if tunnels.get(9000):
            minio = https_without_query(tunnels[9000].url)
        if gateway and minio:
            break
        time.sleep(1)
    if not gateway or not minio:
        fail("Modal did not return https tunnels for 8080 and 9000")
    proc = sandbox.exec(
        "bash",
        "-c",
        f"printf '%s' {gateway!r} > /tmp/public-url && "
        f"printf '%s' {minio!r} > /tmp/minio-public-url",
    )
    proc.wait()
    return gateway, minio


# Bound on one line of remote output this sidecar will emit. A command that
# prints a minified bundle on one line must not materialize it here, and the
# launcher must not have to buffer it either. Wider than the launcher's own
# 8000-character display bound on purpose: the launcher classifies a whole line
# for secrets before truncating it, so its classifier window has to be wider
# than what it displays. Kept in step by a launcher-side test.
STREAM_LINE_CHARS = 20_000

# How many lines may sit between the reader threads and the emitter.
#
# The bound is the point: two readers filling one unbounded queue is an
# amplifier, and a command that prints faster than the launcher reads — `cat` on
# a large log, a verbose test suite — grew it until this process was OOM-killed,
# which loses the command's remaining output *and* its exit status. Small enough
# that the worst case is a few MB rather than the whole output, large enough to
# absorb ordinary jitter between a burst of prints and one `emit`.
OUTPUT_QUEUE_LINES = 256


def stream_exec_output(proc) -> bool:
    """Interleave the remote process's stdout and stderr as they arrive.

    Draining one stream to exhaustion before touching the other can block
    behind a full buffer on the stream nobody is reading, so both are drained
    by threads onto one queue and emitted from this thread — `emit` stays
    single-writer and the launcher still sees one JSON object per line.

    The queue is **bounded and blocking**, which is backpressure rather than a
    drop policy: a full queue stops the reader thread, which stops draining the
    remote pipe, which slows the remote command down — exactly what happens to
    any program piped into a slower consumer. Nothing is discarded, so a chatty
    command is slower under `exec` than in a terminal but its output is still
    complete. The alternative, dropping lines to keep the readers running, was
    rejected because this verb already promises the opposite: `output_truncated`
    makes the launcher fail closed precisely so a caller never reads a clean
    exit over output we silently lost. A drop policy would either have to raise
    that flag — failing every fast test suite — or quietly weaken the one
    guarantee it exists to make.

    Blocking cannot deadlock here: the emitter loop below runs until both
    readers have signalled end of stream, so it is always draining, and the
    launcher reads this process's stdout to EOF under its own deadline.

    Every line is an `ok`-bearing `line` event, the same envelope `run_logs`
    emits: the launcher reads both streaming verbs through one loop, and a
    chunk that did not say `ok` would read there as a structured failure.

    Returns False when a stream ended in an error rather than at end of file.
    A caller cannot tell "the command printed nothing" from "we lost all of
    the command's output" by looking at the stream, so the verb has to say it.
    """
    import queue

    lines: queue.Queue = queue.Queue(maxsize=OUTPUT_QUEUE_LINES)
    failures: list[str] = []

    def drain(name: str, reader) -> None:
        try:
            if reader is None:
                raise TypeError(f"{name} is not readable")
            for line in reader:
                if isinstance(line, bytes):
                    line = line.decode("utf-8", "replace")
                line = line.rstrip("\r\n")
                if len(line) > STREAM_LINE_CHARS:
                    line = line[:STREAM_LINE_CHARS] + "…"
                lines.put((name, line))
        except Exception as exc:  # noqa: BLE001 - a broken stream must not hang exec
            failures.append(name)
            lines.put(("stderr", f"[sidecar: {name} stream ended: {type(exc).__name__}]"))
        finally:
            lines.put(None)

    workers = [
        threading.Thread(target=drain, args=("stdout", proc.stdout), daemon=True),
        threading.Thread(target=drain, args=("stderr", proc.stderr), daemon=True),
    ]
    for worker in workers:
        worker.start()
    finished = 0
    while finished < len(workers):
        item = lines.get()
        if item is None:
            finished += 1
            continue
        stream, line = item
        emit({"ok": True, "verb": "exec", "event": "line", "stream": stream, "line": line})
    for worker in workers:
        worker.join(timeout=5)
    return not failures


def normalized_returncode(returncode):
    """A remote wait status the launcher can use as its own process exit code.

    A negative returncode is a signal death (`-SIGTERM`), reported as
    `128+signal` exactly the way the local `stack exec` path reports one, and
    anything still outside 0-255 collapses to 1 rather than wrapping into some
    other exit code's meaning.

    Returns None when the wait status is not a readable integer, and the caller
    then omits the key. Inventing a 1 there would be worse than useless: the
    launcher's fail-closed guard would never run, and the agent would read
    `exit 1` plus a `result` receipt — which the contract defines as "the
    process exit is the child's code" — and conclude its test suite failed
    when the truth is that the status was unreadable. `bool` is an `int` in
    Python and is not a wait status, so it is refused too.
    """
    if isinstance(returncode, bool) or not isinstance(returncode, int):
        return None
    if returncode < 0:
        returncode = 128 + (-returncode)
    if returncode < 0 or returncode > 255:
        return 1
    return returncode


def exec_supports_workdir(sandbox) -> bool:
    """Whether this SDK's `Sandbox.exec` takes an explicit `workdir=`.

    Probed rather than discovered by catching `TypeError`: a bare `except
    TypeError` also swallows a `TypeError` raised for an unrelated reason and
    retries, and the retry it used to run silently dropped `workdir` — so the
    command ran relative to the image's default directory while the `--dry-run`
    receipt and the agent contract both still promised `/workspace/platform`.
    `uv run --with modal` pins no version, so that branch is one upstream
    signature change away from live.

    A `**kwargs`-only signature does not count: it accepts the keyword and may
    ignore it, which is the silent relocation this check exists to prevent.
    """
    import inspect

    try:
        parameters = inspect.signature(sandbox.exec).parameters
    except (TypeError, ValueError):
        return False
    return "workdir" in parameters


def start_exec(sandbox, argv: list[str], workdir: str, timeout_seconds: int):
    """Start `argv` in `workdir` inside the sandbox.

    argv is a vector the whole way down. Nothing here joins it into a shell
    string, so an argument containing `;` or `$(...)` stays one argument to one
    program instead of becoming syntax — including on the fallback path, where
    `sh -c` receives the caller's argv as separate positional parameters and
    `exec "$@"` replaces the shell with it.
    """
    if exec_supports_workdir(sandbox):
        return sandbox.exec(*argv, workdir=workdir, timeout=timeout_seconds)
    # An SDK without `workdir=` still has to run the command in the checkout:
    # the argv an agent writes is relative to the repository, and the receipt
    # promises that directory. Only the workdir is interpolated, and it is this
    # launcher's own constant.
    return sandbox.exec(
        "sh",
        "-c",
        'cd "$1" || exit 1; shift; exec "$@"',
        "sh",
        workdir,
        *argv,
        timeout=timeout_seconds,
    )


# The certified supervisor's log surface: `modal_neura_start.sh` sets
# `LOG_DIR=/tmp/neura-logs` and every long-running child redirects into it
# (the supervisor itself through `tee -a supervisor.log`). Keep equal to the
# Rust `HOSTED_LOG_SOURCES` table; drift fails a parity test.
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

# A remote `tail -n N` must not be able to hand the launcher an unbounded first
# burst; `--follow` is bounded by the host closing stdin.
MAX_TAIL_LINES = 10_000

# The one source a *finished* sandbox can still answer for. The supervisor is
# the entrypoint, so its output is the sandbox's own stdout/stderr and survives
# the task; every other source is a file in a filesystem that went away with it.
SUPERVISOR_LOG_SOURCE = "supervisor"


def pump(handle, stream: str) -> None:
    """Copy one remote stream to JSONL. Redaction is the launcher's job."""
    if handle is None:
        return
    try:
        for chunk in handle:
            emit({
                "ok": True,
                "verb": "logs",
                "event": "line",
                "stream": stream,
                "line": chunk.rstrip("\r\n"),
            })
    except Exception as exc:  # noqa: BLE001 - a broken remote stream is EOF, not a crash
        emit({
            "ok": True,
            "verb": "logs",
            "event": "stream_error",
            "stream": stream,
            "line": f"[{stream} stream ended: {type(exc).__name__}]",
        })


def cancel_on_stdin_close(proc) -> None:
    """Cancel the *remote* exec when the host closes stdin.

    ADR 0001 §11 rejects killing this sidecar's process group as a follow
    cancel: it would not stop `sandbox.exec` and could signal a recycled pid.
    The host keeps stdin open for the life of a follow and closes it to cancel,
    which this watcher turns into `proc.terminate()` on the remote `tail` —
    never on the sandbox.
    """

    def watch() -> None:
        try:
            sys.stdin.read()
        except Exception:  # noqa: BLE001 - any read failure means "cancel"
            pass
        try:
            proc.terminate()
        except Exception:  # noqa: BLE001 - already finished is success
            pass

    threading.Thread(target=watch, daemon=True).start()


def finished_returncode(sandbox):
    """The sandbox's own exit code if its task has finished, else `None`.

    An unreadable poll answers `None`: it proves neither life nor death, and
    the live read below is the branch that degrades honestly when it is wrong
    (it reports the exec failure), whereas the terminated branch would report a
    truncated log as if it were the whole story.
    """
    try:
        return sandbox.poll()
    except Exception:  # noqa: BLE001 - an unreadable poll is not a death
        return None


def run_terminated_logs(sandbox, source: str, tail: int, returncode: int) -> None:
    """Serve a finished sandbox's own output, because `tail` cannot run in it.

    `sandbox.exec` needs a live task. Once the entrypoint has exited there is
    nothing to exec into and `LOG_DIR` is gone with the filesystem, so the read
    the live path performs is not merely empty — it fails. That is what
    platform#250 hit: `stack up` died with `hosted_sandbox_exited` and pointed
    at `stack logs` for the reason, and the only way to actually recover the
    supervisor's last words was to read the terminated sandbox's stdout through
    the SDK by hand, bypassing the launcher's redactor entirely.

    The certified supervisor is the entrypoint, so the sandbox's stdout and
    stderr *are* the supervisor log, and they outlive the task. They are
    reported through the same `line` and `eof` events as a live read, which is
    what puts them through the same host-side redactor.
    """
    if source != SUPERVISOR_LOG_SOURCE:
        fail(
            f"the hosted Modal sandbox has exited (returncode {returncode}) and "
            f"{LOG_DIR} went with its filesystem, so `{source}` can no longer be "
            f"read; `{SUPERVISOR_LOG_SOURCE}` is still served from the sandbox's "
            f"own output"
        )
    for stream in ("stdout", "stderr"):
        handle = getattr(sandbox, stream, None)
        if handle is None:
            continue
        # `tail -n N` keeps the *last* N lines, so the fallback has to buffer
        # rather than stream: the reason a supervisor exited is at the end.
        kept: collections.deque = collections.deque(maxlen=tail)
        broke = None
        try:
            for chunk in handle:
                if isinstance(chunk, bytes):
                    chunk = chunk.decode("utf-8", "replace")
                kept.append(chunk.rstrip("\r\n"))
        except Exception as exc:  # noqa: BLE001 - a broken stream is EOF, not a crash
            broke = exc
        for line in kept:
            emit({
                "ok": True,
                "verb": "logs",
                "event": "line",
                "stream": stream,
                "line": line,
            })
        if broke is not None:
            emit({
                "ok": True,
                "verb": "logs",
                "event": "stream_error",
                "stream": stream,
                "line": f"[{stream} stream ended: {type(broke).__name__}]",
            })
    # Zero, not the sandbox's own exit code: `returncode` on this event is the
    # *reader's*, and the launcher fails `stack logs` on a non-zero one. The
    # read succeeded. The sandbox's exit is already the subject of
    # `hosted_sandbox_exited` and of `stack status`, and reporting it here would
    # turn a successful diagnosis into `hosted_log_unavailable`.
    emit({
        "ok": True,
        "verb": "logs",
        "event": "eof",
        "source": source,
        "returncode": 0,
    })


def run_logs(modal, request: dict) -> None:
    source = request.get("source")
    if source not in LOG_SOURCES:
        fail(f"unknown hosted log source: {source!r}")
    sandbox_id = request.get("sandbox_id")
    if not isinstance(sandbox_id, str) or not sandbox_id:
        fail("logs requires sandbox_id")
    try:
        tail = int(request.get("tail") or 0)
    except (TypeError, ValueError):
        fail("logs tail must be an integer")
    tail = max(0, min(tail, MAX_TAIL_LINES))
    follow = bool(request.get("follow"))
    try:
        sandbox = modal.Sandbox.from_id(sandbox_id)
    except Exception as exc:  # noqa: BLE001 - report, never guess
        fail(f"logs sandbox lookup failed: {exc}")
    # Ask before exec'ing, not after it throws: choosing the fallback from an
    # observation rather than from the shape of an SDK exception is what keeps
    # "the sandbox is gone" distinguishable from "the exec itself broke".
    finished = finished_returncode(sandbox)
    if finished is not None:
        # A follow on a finished sandbox has nothing left to wait for; draining
        # what it produced and ending is the honest answer, not a hang.
        run_terminated_logs(sandbox, source, tail, int(finished))
        return
    argv = ["tail", "-n", str(tail)]
    if follow:
        # `-F` (not `-f`) so a log the supervisor has not created yet is picked
        # up when it appears, instead of failing the whole follow.
        argv.append("-F")
    argv.append(f"{LOG_DIR}/{LOG_SOURCES[source]}")
    try:
        proc = sandbox.exec(*argv)
    except Exception as exc:  # noqa: BLE001 - report, never guess
        fail(f"logs exec failed: {exc}")
    if follow:
        cancel_on_stdin_close(proc)
    errors = threading.Thread(target=pump, args=(proc.stderr, "stderr"), daemon=True)
    errors.start()
    pump(proc.stdout, "stdout")
    errors.join(timeout=10)
    try:
        returncode = proc.wait()
    except Exception as exc:  # noqa: BLE001 - an unreadable exit is not a zero
        fail(f"logs wait failed: {exc}")
    emit({
        "ok": True,
        "verb": "logs",
        "event": "eof",
        "source": source,
        "returncode": None if returncode is None else int(returncode),
    })


def recover_sandbox_id(request: dict) -> str:
    import modal

    name = request.get("sandbox_name")
    if not isinstance(name, str) or not name:
        fail("terminate requires sandbox_id or sandbox_name")
    errors: list[str] = []
    # Two different failures wear the same face here, and the launcher deletes a
    # record on one and keeps it on the other: "the inventory was readable and
    # this name is not in it" is evidence of absence, while "the inventory could
    # not be read" is evidence of nothing at all. An unreadable listing reported
    # as absence would delete the only handle to a sandbox that may still be
    # running and billing — the orphan this reap exists to prevent, created by
    # the reap itself.
    listing_readable = False
    try:
        for sandbox in modal.Sandbox.list():
            object_id = getattr(sandbox, "object_id", None)
            if object_id and getattr(sandbox, "name", None) == name:
                return object_id
        listing_readable = True
    except Exception as exc:
        errors.append(f"list: {exc}")
    try:
        object_id = modal.Sandbox.from_name("repobox-hosted", name).object_id
        if object_id:
            return object_id
        # Resolved the name to no id: there is nothing to terminate.
        absent_by_name = True
    except Exception as exc:
        errors.append(f"from_name: {exc}")
        absent_by_name = looks_absent(exc)
    if listing_readable and absent_by_name:
        # Both rungs ran and agreed the name is gone. This is the only shape
        # that lets the launcher clear the record.
        fail(
            f"sandbox `{name}` is in neither this account's sandbox list nor its name index",
            kind="sandbox_absent",
        )
    detail = "; ".join(errors) if errors else f"sandbox `{name}` was not found"
    fail(f"could not recover sandbox_id for `{name}`: {detail}")


def read_request(verb: str) -> dict:
    """One JSON request from stdin.

    Every verb but `logs` reads to EOF, which is the shape the launcher has
    always written. `logs` reads exactly one line and leaves the pipe open,
    because for a follow the rest of stdin is the cancel channel.
    """
    raw = sys.stdin.readline() if verb == "logs" else sys.stdin.read()
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        fail(f"invalid sidecar request: {exc}")
    return {}


def main() -> None:
    if len(sys.argv) < 2:
        fail("sidecar verb required")
    verb = sys.argv[1]
    request = read_request(verb)
    if verb == "reserve":
        emit({"ok": True, "verb": "reserve", "launch_id": request.get("launch_id"), "sandbox_name": request.get("sandbox_name")})
        return
    try:
        import modal
    except ImportError as exc:
        fail(f"modal sdk unavailable: {exc}", kind="sdk_unavailable")
    if verb == "create":
        repo_root = Path(str(request.get("repo_root") or ""))
        frontend_root = Path(str(request.get("frontend_root") or ""))
        db_mode = str(request.get("db_mode") or "postgres")
        stack = str(request.get("stack") or "full")
        image = load_build_image()(modal, repo_root, frontend_root, db_mode, stack)
        sandbox = modal.Sandbox.create(
            "bash", "/workspace/start.sh",
            app=modal.App.lookup("repobox-hosted", create_if_missing=True),
            image=image,
            secrets=[modal.Secret.from_dict(load_secret_dict())],
            encrypted_ports=[8080, 9000],
            timeout=int(request.get("timeout_seconds") or 21600),
            idle_timeout=int(request.get("idle_timeout_seconds") or 7200),
            # Certified bake size from modal_neura_sandbox.py; PR2 stub used 1/512.
            cpu=4, memory=8192, name=request.get("sandbox_name"),
            tags={"purpose": "repobox-hosted", "workspace_id": str(request.get("workspace_id") or ""),
                  "host_id": str(request.get("host_id") or ""), "environment": str(request.get("environment") or "")},
        )
        gateway, minio = wait_and_write_public_urls(sandbox)
        emit({
            "ok": True,
            "verb": "create",
            "sandbox_id": sandbox.object_id,
            "sandbox_name": request.get("sandbox_name"),
            "cache_hit": False,
            "db_mode": db_mode,
            "stack": stack,
            "tunnels": {"8080": gateway, "9000": minio},
        })
        return
    if verb == "exec":
        argv = request.get("argv")
        if (
            not isinstance(argv, list)
            or not argv
            or not all(isinstance(item, str) for item in argv)
        ):
            fail("exec requires a non-empty argv array of strings")
        sandbox_id = request.get("sandbox_id")
        if not sandbox_id:
            sandbox_id = recover_sandbox_id(request)
        try:
            sandbox = modal.Sandbox.from_id(sandbox_id)
        except Exception as exc:  # noqa: BLE001 - a gone sandbox is a normal failure
            fail(f"exec could not open the recorded sandbox: {exc}")
        workdir = str(request.get("workdir") or "/workspace/platform")
        timeout_seconds = int(request.get("exec_timeout_seconds") or 3600)
        proc = start_exec(sandbox, argv, workdir, timeout_seconds)
        complete = stream_exec_output(proc)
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
        returncode = normalized_returncode(proc.wait())
        if returncode is not None:
            payload["returncode"] = returncode
        if not complete:
            # Output is half of what `exec` returns. A caller cannot tell "the
            # command printed nothing" from "we lost all of its output", so the
            # verb says which one happened and the launcher fails closed.
            payload["output_truncated"] = True
        emit(payload)
        return
    if verb == "poll":
        # Liveness, not readiness. `Sandbox.poll()` returns None while the task
        # is running and the entrypoint's exit code once it has finished. The
        # audit's P0 sandbox died 80s in and the host kept probing its gateway
        # for four more minutes because nothing ever asked this question.
        sandbox_id = request.get("sandbox_id")
        if not isinstance(sandbox_id, str) or not sandbox_id:
            fail("poll requires sandbox_id")
        try:
            returncode = modal.Sandbox.from_id(sandbox_id).poll()
        except Exception as exc:  # noqa: BLE001 - an unreadable poll is not a death
            fail(f"poll failed: {exc}")
        emit({
            "ok": True,
            "verb": "poll",
            "sandbox_id": sandbox_id,
            "running": returncode is None,
            "returncode": None if returncode is None else int(returncode),
        })
        return
    if verb == "logs":
        run_logs(modal, request)
        return
    if verb == "terminate":
        sandbox_id = request.get("sandbox_id")
        if not sandbox_id:
            sandbox_id = recover_sandbox_id(request)
        already_gone = False
        try:
            modal.Sandbox.from_id(sandbox_id).terminate()
        except Exception as exc:  # noqa: BLE001 - already-gone is success only with a proven id
            if not looks_absent(exc):
                fail(f"terminate failed: {exc}")
            # The id was proven and the sandbox is not there: nothing was
            # terminated by this call. The TTL reap reports that distinction
            # rather than claiming a kill it did not make.
            already_gone = True
        emit({"ok": True, "verb": "terminate", "sandbox_id": sandbox_id, "already_gone": already_gone})
        return
    fail(f"unsupported sidecar verb: {verb}")


if __name__ == "__main__":
    # Every uncaught exception becomes a structured failure line plus a full
    # traceback on stderr. Without this, a real Modal failure (image bake abort,
    # expired token, tunnel timeout) reached the launcher as "no JSON on stdout"
    # and was reported as a missing toolchain with an "install uv" remedy.
    try:
        main()
    except SystemExit:
        raise
    except BaseException as exc:  # noqa: BLE001 - report, then re-raise the trace
        import traceback

        traceback.print_exc()
        fail(f"{sys.argv[1] if len(sys.argv) > 1 else 'sidecar'} failed: {type(exc).__name__}: {exc}")
