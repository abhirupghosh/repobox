"""Persistent browser sessions and bounded artifact transport through Daytona."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import tempfile
import uuid


REMOTE_BASE = "/tmp/repobox-browser"
DEPENDENCY_ROOT = "/opt/repobox-browser"
PLAYWRIGHT_VERSION = "1.60.0"
MAX_REQUEST_BYTES = 512 * 1024
MAX_RESPONSE_BYTES = 1024 * 1024
MAX_ARTIFACT_BYTES = 512 * 1024 * 1024

# Keep a shared dependency lease in the Node process itself. The installer
# requires the exclusive lease, including before a new worker has a socket.
LOCKED_WORKER = r'''import fcntl, os, stat, sys
root = sys.argv[1]
lock = os.open(os.path.join(root, ".setup.lock"), os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
info = os.fstat(lock)
if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
    raise ValueError("unsafe dependency lock")
fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
os.set_inheritable(lock, True)
os.execvpe(sys.argv[2], sys.argv[2:], os.environ)
'''

# The command line contains paths only. The request is consumed and unlinked
# before contacting the worker, including when connection or decoding fails.
SOCKET_CLIENT = r'''import json, os, socket, sys, time
root, request_path, wait = sys.argv[1], sys.argv[2], float(sys.argv[3])
try:
    with open(request_path, "rb") as source:
        request = source.read(524289)
    if len(request) > 524288:
        raise ValueError("request too large")
    json.loads(request)
finally:
    os.unlink(request_path)
deadline = time.monotonic() + wait
while True:
    connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    connection.settimeout(90)
    try:
        connection.connect(os.path.join(root, "control.sock"))
        break
    except (FileNotFoundError, ConnectionRefusedError):
        connection.close()
        if time.monotonic() >= deadline:
            print(json.dumps({"ok":False,"error":{"code":"browser_session_unavailable","message":"The browser worker did not answer. Inspect or close this session before retrying."}}))
            sys.exit(0)
        time.sleep(0.2)
try:
    connection.sendall(request + b"\n")
    answer = bytearray()
    while b"\n" not in answer:
        chunk = connection.recv(65536)
        if not chunk:
            raise ConnectionError("worker closed before responding")
        answer.extend(chunk)
        if len(answer) > 1048576:
            raise ValueError("response too large")
    response = json.loads(bytes(answer).split(b"\n", 1)[0])
    print(json.dumps(response, separators=(",", ":")))
except Exception:
    print(json.dumps({"ok":False,"error":{"code":"browser_action_outcome_unknown","message":"The browser response was lost. Observe this session before issuing another mutation."}}))
finally:
    connection.close()
'''

DEPENDENCY_PROBE = r'''import fcntl, json, os, pathlib, stat, subprocess, sys
dependencies, version = sys.argv[1:]
try:
    for directory in (dependencies, os.path.join(dependencies, "node_modules"), os.path.join(dependencies, "browsers")):
        info = os.lstat(directory)
        if not stat.S_ISDIR(info.st_mode) or os.path.realpath(directory) != directory:
            raise ValueError("unsafe dependency directory")
    lock_path = os.path.join(dependencies, ".setup.lock")
    if os.path.lexists(lock_path):
        lock = os.open(lock_path, os.O_RDONLY | os.O_NOFOLLOW)
        try:
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        finally:
            os.close(lock)
except (OSError, ValueError):
    print("browser_dependencies_missing")
    sys.exit(3)
package = pathlib.Path(dependencies) / "node_modules/playwright/package.json"
if not package.is_file() or json.loads(package.read_text()).get("version") != version:
    print("browser_dependencies_missing")
    sys.exit(3)
for command in ("node", "ffmpeg", "ffprobe", "Xvfb", "xvfb-run", "xauth"):
    import shutil
    if not shutil.which(command):
        print("browser_dependencies_missing")
        sys.exit(3)
try:
    environment = {**os.environ, "PLAYWRIGHT_BROWSERS_PATH": os.path.join(dependencies, "browsers")}
    executable = subprocess.check_output(["node", "-e", "process.stdout.write(require(process.argv[1]).chromium.executablePath())", str(package.parent)], env=environment, timeout=15, stderr=subprocess.DEVNULL).decode()
    if not os.path.isfile(executable) or not os.access(executable, os.X_OK):
        raise ValueError("Chromium unavailable")
except (OSError, ValueError, subprocess.SubprocessError):
    print("browser_dependencies_missing")
    sys.exit(3)
print(json.dumps({"ready":True,"playwright_version":version}))
'''

PREPARE_ROOT = r'''import os, stat, sys
base, root = sys.argv[1:]
try:
    os.mkdir(base, 0o700)
except FileExistsError:
    info = os.lstat(base)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
        print("browser_directory_unsafe")
        sys.exit(4)
    os.chmod(base, 0o700)
try:
    os.mkdir(root, 0o700)
except FileExistsError:
    print("browser_session_exists")
    sys.exit(5)
os.mkdir(os.path.join(root, "requests"), 0o700)
print("ready")
'''


VALIDATE_SESSION_ROOT = r'''import os, stat, sys
base, root = sys.argv[1:]
for path in (base, root, os.path.join(root, "requests")):
    info = os.lstat(path)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) & 0o077:
        raise ValueError("browser directory is not private and owned")
    if os.path.realpath(path) != path:
        raise ValueError("browser directory contains a symlink")
client = os.lstat(os.path.join(root, "socket-client.py"))
if not stat.S_ISREG(client.st_mode) or client.st_uid != os.getuid():
    raise ValueError("invalid browser client")
'''

VERIFY_ARTIFACT = r'''import hashlib, json, os, stat, sys
base, session, run, filename, limit = sys.argv[1:]
for directory in (base, os.path.join(base, session)):
    info = os.lstat(directory)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) & 0o077:
        raise ValueError("artifact session directory is not private and owned")
path = base
for component in (session, "runs", run, filename):
    path = os.path.join(path, component)
    info = os.lstat(path)
    if stat.S_ISLNK(info.st_mode):
        raise ValueError("symlink refused")
    if component != filename and not stat.S_ISDIR(info.st_mode):
        raise ValueError("non-directory parent")
if not stat.S_ISREG(info.st_mode) or info.st_size > int(limit):
    raise ValueError("invalid artifact")
if os.path.realpath(path) != path:
    raise ValueError("artifact escaped owned directory")
digest = hashlib.sha256()
with open(path, "rb") as artifact:
    for block in iter(lambda: artifact.read(1024 * 1024), b""):
        digest.update(block)
print(json.dumps({"sha256":digest.hexdigest(),"size_bytes":info.st_size}))
'''


PREPARE_INSTALL = r'''import os, pathlib, socket, stat, sys
base, dependencies, staging = sys.argv[1:]
# Check every ancestor: a symlinked /opt or install root must not redirect
# a privileged installer or the SDK uploads that immediately follow this step.
for path in reversed(pathlib.Path(dependencies).parents):
    info = os.lstat(path)
    if not stat.S_ISDIR(info.st_mode) or stat.S_ISLNK(info.st_mode):
        raise ValueError("unsafe install parent")
try:
    os.mkdir(dependencies, 0o755)
except FileExistsError:
    pass
for path in (dependencies, os.path.join(dependencies, "node_modules"), os.path.join(dependencies, "browsers")):
    try:
        info = os.lstat(path)
    except FileNotFoundError:
        continue
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) & 0o022:
        raise ValueError("unsafe dependency directory")
if os.path.lexists(base):
    info = os.lstat(base)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) & 0o077:
        raise ValueError("unsafe session base")
    for entry in os.scandir(base):
        if not entry.is_dir(follow_symlinks=False):
            continue
        connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        connection.settimeout(2)
        try:
            connection.connect(os.path.join(entry.path, "control.sock"))
        except (FileNotFoundError, ConnectionRefusedError):
            continue
        else:
            print("browser_setup_active_session")
            sys.exit(6)
        finally:
            connection.close()
os.mkdir(staging, 0o700)
print("ready")
'''

INSTALL_DEPENDENCIES = r'''import fcntl, json, os, pathlib, shutil, stat, subprocess, sys
root, staging, version = sys.argv[1:]
for directory in (root, staging):
    info = os.lstat(directory)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or os.path.realpath(directory) != directory:
        raise ValueError("unsafe install directory")
lock = os.open(os.path.join(root, ".setup.lock"), os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
info = os.fstat(lock)
if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
    raise ValueError("unsafe installer lock")
try:
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    print("browser_setup_busy")
    sys.exit(7)
for name in ("package.json", "package-lock.json"):
    source = pathlib.Path(staging) / name
    info = os.lstat(source)
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
        raise ValueError("unsafe package input")
    target = pathlib.Path(root) / name
    if os.path.lexists(target):
        info = os.lstat(target)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
            raise ValueError("unsafe package target")
package = json.loads((pathlib.Path(staging) / "package.json").read_text())
lockfile = json.loads((pathlib.Path(staging) / "package-lock.json").read_text())
if package.get("dependencies", {}).get("playwright") != version or lockfile.get("packages", {}).get("node_modules/playwright", {}).get("version") != version:
    raise ValueError("package version mismatch")
if not shutil.which("node") or not shutil.which("npm"):
    print("browser_setup_node_missing")
    sys.exit(8)
# npm rejects loading the same path as both user and global configuration.
# Distinct empty private files also avoid consulting sandbox user credentials.
for config in ("user.npmrc", "global.npmrc"):
    descriptor = os.open(os.path.join(staging, config), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    os.close(descriptor)
environment = {**os.environ, "DEBIAN_FRONTEND":"noninteractive", "PLAYWRIGHT_BROWSERS_PATH":os.path.join(root, "browsers"), "NPM_CONFIG_USERCONFIG":os.path.join(staging, "user.npmrc"), "NPM_CONFIG_GLOBALCONFIG":os.path.join(staging, "global.npmrc")}
def run(arguments, timeout):
    subprocess.run(arguments, cwd=root, env=environment, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=timeout, check=True)
phase = "system_packages"
try:
    if any(not shutil.which(tool) for tool in ("ffmpeg", "ffprobe", "Xvfb", "xvfb-run", "xauth")):
        if os.geteuid() != 0:
            print("browser_setup_root_required")
            sys.exit(9)
        run(["apt-get", "update", "-qq"], 120)
        run(["apt-get", "install", "-y", "--no-install-recommends", "ffmpeg", "xvfb", "xauth"], 180)
    for name in ("package.json", "package-lock.json"):
        os.replace(os.path.join(staging, name), os.path.join(root, name))
    phase = "npm"
    run(["npm", "ci", "--ignore-scripts", "--omit=dev", "--no-audit", "--no-fund"], 150)
    phase = "chromium"
    run(["node", os.path.join(root, "node_modules/playwright/cli.js"), "install", "--with-deps", "chromium"], 420)
except (OSError, subprocess.SubprocessError):
    print("browser_setup_" + phase + "_failed")
    sys.exit(10)
finally:
    os.close(lock)
print("ready")
'''


READ_TRANSPORT = r'''import json, os, stat, sys
root = sys.argv[1]
file = os.path.join(root, "transport.json")
info = os.lstat(file)
if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_size > 4096:
    raise ValueError("invalid transport identity")
with open(file) as source:
    print(json.dumps(json.load(source)))
'''

RECOVER_MANIFEST = r'''import datetime, hashlib, json, os, re, stat, subprocess, sys, tempfile, time
root, session, run, limit = sys.argv[1:]
deadline = time.monotonic() + 60
def unobserved():
    print(json.dumps({"schema_version":1,"id":run,"session_id":session,"status":"incomplete","artifacts":[],"stop_reason":"start_not_observed","ended_at":datetime.datetime.now(datetime.timezone.utc).isoformat()}))
    sys.exit(0)
def validation_timeout():
    print("browser_recovery_validation_timeout")
    sys.exit(12)
def validation_failed():
    print("browser_recovery_validation_failed")
    sys.exit(13)
for directory in (root, os.path.join(root, "runs"), os.path.join(root, "runs", run)):
    try:
        info = os.lstat(directory)
    except FileNotFoundError:
        if directory == root:
            raise
        unobserved()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or os.path.realpath(directory) != directory:
        raise ValueError("invalid owned run directory")
file = os.path.join(directory, "manifest.json")
try:
    info = os.lstat(file)
except FileNotFoundError:
    unobserved()
if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_size > 131072:
    raise ValueError("invalid manifest file")
with open(file) as source:
    manifest = json.load(source)
if manifest.get("schema_version") != 1 or manifest.get("id") != run or manifest.get("session_id") != session:
    raise ValueError("manifest identity mismatch")
artifacts = manifest.get("artifacts")
if not isinstance(artifacts, list) or len(artifacts) > 100:
    raise ValueError("invalid artifact list")
valid = []
for artifact in artifacts:
    try:
        name = artifact["filename"]
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,180}", name):
            raise ValueError("invalid artifact filename")
        artifact_path = os.path.join(directory, name)
        info = os.lstat(artifact_path)
        if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= int(limit) or info.st_size != artifact["bytes"]:
            raise ValueError("invalid artifact file")
        if os.path.realpath(artifact_path) != artifact_path or artifact.get("kind") not in ("image", "video"):
            raise ValueError("invalid artifact kind or path")
        digest = hashlib.sha256()
        with open(artifact_path, "rb") as source:
            for block in iter(lambda: source.read(1024 * 1024), b""):
                if time.monotonic() >= deadline:
                    validation_timeout()
                digest.update(block)
        if digest.hexdigest() != artifact["sha256"]:
            raise ValueError("artifact hash mismatch")
        if time.monotonic() >= deadline:
            validation_timeout()
        try:
            probe = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name,width,height:format=duration", "-of", "json", artifact_path], capture_output=True, timeout=min(10, deadline-time.monotonic()), check=True)
        except subprocess.TimeoutExpired:
            validation_timeout()
        except (OSError, subprocess.CalledProcessError):
            validation_failed()
        media = json.loads(probe.stdout)
        stream = media["streams"][0]
        if stream["width"] != artifact["width"] or stream["height"] != artifact["height"]:
            raise ValueError("artifact dimensions mismatch")
        if artifact["kind"] == "video" and (stream["codec_name"] != "h264" or float(media.get("format", {}).get("duration", 0)) <= 0):
            raise ValueError("artifact encoding mismatch")
        valid.append(artifact)
    except (FileNotFoundError, ValueError, TypeError, KeyError, IndexError):
        continue
    except OSError:
        validation_failed()
changed = False
if manifest.get("status") in ("recording", "starting"):
    manifest["status"] = "incomplete"
    manifest["stop_reason"] = "browser_worker_exited"
    changed = True
elif manifest.get("status") not in ("complete", "incomplete"):
    raise ValueError("invalid manifest status")
if len(valid) != len(artifacts):
    manifest["status"] = "incomplete"
    manifest["stop_reason"] = "artifact_recovery_failed"
    changed = True
manifest["artifacts"] = valid
if changed:
    manifest["ended_at"] = datetime.datetime.now(datetime.timezone.utc).isoformat()
    fd, temporary = tempfile.mkstemp(prefix=".recovery-", dir=directory)
    try:
        with os.fdopen(fd, "w") as output:
            json.dump(manifest, output, separators=(",", ":"))
            output.write("\n")
        os.replace(temporary, file)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)
print(json.dumps(manifest, separators=(",", ":")))
'''


class BrowserError(Exception):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


def owned_id(value, prefix: str) -> str:
    if not isinstance(value, str) or not value.startswith(prefix):
        raise BrowserError("browser_invalid_id", f"Expected a {prefix} UUID identifier.")
    try:
        parsed = uuid.UUID(value[len(prefix):])
    except (ValueError, AttributeError):
        raise BrowserError("browser_invalid_id", f"Expected a {prefix} UUID identifier.") from None
    if value != prefix + str(parsed):
        raise BrowserError("browser_invalid_id", "Browser identifiers must use canonical lowercase UUIDs.")
    return value


def artifact_filename(value) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,180}", value):
        raise BrowserError("browser_invalid_artifact", "Use an artifact filename from the run manifest, without directories.")
    return value


def root_for(session_id: str) -> str:
    return f"{REMOTE_BASE}/{owned_id(session_id, 'bs_')}"


def remote_session(session_id: str) -> str:
    return f"repobox-browser-{owned_id(session_id, 'bs_')}"


def _checked_exec(sandbox, argv, timeout=120):
    response = sandbox.process.exec(shlex.join(argv), timeout=timeout)
    if getattr(response, "exit_code", None) != 0:
        raise BrowserError("browser_transport_failed", "The sandbox browser transport failed. Inspect the session before retrying.")
    return str(getattr(response, "result", "") or "")


def _upload_bytes(sandbox, content: bytes, remote_path: str) -> None:
    descriptor, local_path = tempfile.mkstemp(prefix="repobox-browser-")
    try:
        with os.fdopen(descriptor, "wb") as output:
            output.write(content)
        sandbox.fs.upload_file(local_path, remote_path, timeout=120)
        _checked_exec(sandbox, ["chmod", "600", remote_path], timeout=30)
    finally:
        os.unlink(local_path)


def _worker_source(filename: str) -> bytes:
    local = Path(__file__).with_name(filename)
    if not local.is_file():
        local = Path(__file__).parent.parent / "browser" / filename
    try:
        return local.read_bytes()
    except OSError:
        raise BrowserError("browser_worker_missing", "The packaged browser worker is missing. Reinstall repobox.") from None


def worker_request(sandbox, session_id: str, request: dict, *, wait=0) -> dict:
    root = root_for(session_id)
    if not isinstance(request, dict) or not isinstance(request.get("method"), str):
        raise BrowserError("browser_invalid_request", "A browser request requires a method.")
    request = {**request, "request_id": request.get("request_id") or str(uuid.uuid4())}
    encoded = json.dumps(request, separators=(",", ":")).encode()
    if len(encoded) > MAX_REQUEST_BYTES:
        raise BrowserError("browser_request_too_large", "The browser request exceeds 512 KiB.")
    _checked_exec(sandbox, ["python3", "-c", VALIDATE_SESSION_ROOT, REMOTE_BASE, root], timeout=30)
    remote_path = f"{root}/requests/{uuid.uuid4()}.json"
    try:
        _upload_bytes(sandbox, encoded, remote_path)
        raw = _checked_exec(
            sandbox, ["python3", f"{root}/socket-client.py", root, remote_path, str(wait)],
            timeout=150,
        )
    finally:
        # The client normally unlinks before sending. This also handles an
        # upload, chmod or process-start failure before the client could run.
        try:
            _checked_exec(sandbox, ["rm", "-f", "--", remote_path], timeout=30)
        except Exception:
            pass
    if len(raw.encode()) > MAX_RESPONSE_BYTES:
        raise BrowserError("browser_response_too_large", "The browser response exceeded its transport limit.")
    try:
        response = json.loads(raw)
    except (ValueError, TypeError):
        raise BrowserError("browser_action_outcome_unknown", "The worker returned no usable response. Observe before repeating an action.") from None
    if not isinstance(response, dict) or response.get("ok") is not True:
        error = response.get("error", {}) if isinstance(response, dict) else {}
        code = str(error.get("code", "browser_worker_failed"))
        if re.fullmatch(r"[a-z0-9_]{1,80}", code) and not code.startswith("browser_"):
            code = "browser_" + code
        if not re.fullmatch(r"browser_[a-z0-9_]{1,80}", code):
            code = "browser_worker_failed"
        raise BrowserError(code, str(error.get("message", "The browser worker refused this operation."))[:1000])
    data = response.get("data")
    if not isinstance(data, dict):
        raise BrowserError("browser_protocol_invalid", "The browser worker returned invalid data.")
    return data


def _looks_absent(error: Exception) -> bool:
    try:
        from daytona import DaytonaNotFoundError
    except ImportError:
        DaytonaNotFoundError = ()
    return isinstance(error, DaytonaNotFoundError) or getattr(error, "status_code", None) == 404


def worker_state(sandbox, session_id: str) -> str:
    """An unreadable command is unknown, never evidence of an exited worker."""
    root = root_for(session_id)
    try:
        # Only absence of the whole exact named session proves it is gone.
        # A missing individual command does not prove that no worker is alive.
        if hasattr(sandbox.process, "get_session"):
            try:
                sandbox.process.get_session(remote_session(session_id))
            except Exception as error:
                return "absent" if _looks_absent(error) else "unknown"
        _checked_exec(sandbox, ["python3", "-c", VALIDATE_SESSION_ROOT, REMOTE_BASE, root], timeout=30)
        identity = json.loads(_checked_exec(sandbox, ["python3", "-c", READ_TRANSPORT, root], timeout=30))
        if identity.get("session_id") != session_id or not isinstance(identity.get("command_id"), str) or not identity["command_id"]:
            return "unknown"
        command = sandbox.process.get_session_command(remote_session(session_id), identity["command_id"])
        exit_code = getattr(command, "exit_code", None)
        if type(exit_code) is int:
            return "exited"
        return "running" if exit_code is None else "unknown"
    except Exception:
        return "unknown"


def request_browser(sandbox, request: dict) -> dict:
    session_id = owned_id(request.get("session_id"), "bs_")
    operation = request.get("request")
    try:
        return worker_request(sandbox, session_id, operation)
    except BrowserError as error:
        if error.code not in ("browser_session_unavailable", "browser_action_outcome_unknown", "browser_transport_failed"):
            raise
        if not isinstance(operation, dict) or operation.get("method") not in ("record.stop", "record.view"):
            raise
        run_id = owned_id(operation.get("run_id"), "ev_")
        if worker_state(sandbox, session_id) not in ("exited", "absent"):
            raise
        # This is a filesystem recovery, never a replay of a possibly executed
        # stop. A dead worker cannot still be mutating its manifest or files.
        recovered = sandbox.process.exec(shlex.join(["python3", "-c", RECOVER_MANIFEST, root_for(session_id), session_id, run_id, str(MAX_ARTIFACT_BYTES)]), timeout=90)
        exit_code = getattr(recovered, "exit_code", None)
        if exit_code == 12:
            raise BrowserError("browser_recovery_validation_timeout", "Artifact validation timed out. The manifest was preserved unchanged; retry viewing or stopping this run.")
        if exit_code == 13:
            raise BrowserError("browser_recovery_validation_failed", "Artifact validation could not run reliably. The manifest was preserved unchanged; inspect ffprobe and sandbox storage before retrying.")
        if exit_code != 0:
            raise BrowserError("browser_manifest_invalid", "The stopped worker's owned run manifest could not be read safely.")
        try:
            return json.loads(str(getattr(recovered, "result", "")))
        except ValueError:
            raise BrowserError("browser_manifest_invalid", "The stopped worker's run manifest could not be recovered.") from None


def dependencies_ready(sandbox) -> bool:
    response = sandbox.process.exec(shlex.join(["python3", "-c", DEPENDENCY_PROBE, DEPENDENCY_ROOT, PLAYWRIGHT_VERSION]), timeout=30)
    return getattr(response, "exit_code", None) == 0


def setup_browser(sandbox, request: dict) -> dict:
    if dependencies_ready(sandbox):
        return {"ready": True, "changed": False, "playwright_version": PLAYWRIGHT_VERSION}
    staging = f"{DEPENDENCY_ROOT}/.setup-{uuid.uuid4()}"
    prepared = sandbox.process.exec(shlex.join(["python3", "-c", PREPARE_INSTALL, REMOTE_BASE, DEPENDENCY_ROOT, staging]), timeout=60)
    if getattr(prepared, "exit_code", None) != 0:
        if str(getattr(prepared, "result", "")).strip() == "browser_setup_active_session":
            raise BrowserError("browser_setup_active_session", "Close this sandbox's browser sessions before changing their dependencies.")
        raise BrowserError("browser_setup_directory_unsafe", "Browser setup requires owned, nonsymlink dependency and session directories.")
    try:
        for filename in ("package.json", "package-lock.json"):
            _upload_bytes(sandbox, _worker_source(filename), f"{staging}/{filename}")
        installed = sandbox.process.exec(shlex.join(["python3", "-c", INSTALL_DEPENDENCIES, DEPENDENCY_ROOT, staging, PLAYWRIGHT_VERSION]), timeout=900)
        if getattr(installed, "exit_code", None) != 0:
            reason = str(getattr(installed, "result", "")).strip()
            messages = {
                "browser_setup_system_packages_failed": "Browser setup could not install Debian ffmpeg/Xvfb packages. Check apt repository connectivity and package-manager locks, then retry setup.",
                "browser_setup_npm_failed": "Browser setup could not install the pinned Playwright npm lockfile. Check registry.npmjs.org connectivity and available disk space, then retry setup.",
                "browser_setup_chromium_failed": "Browser setup could not install pinned Chromium and its system libraries. Check Playwright download connectivity, apt locks, available disk space and root permissions, then retry setup.",
                "browser_setup_busy": "Another dependency installer is active. Inspect it before running setup again.",
                "browser_setup_node_missing": "This sandbox must provide Node and npm before browser setup can run.",
                "browser_setup_root_required": "Browser system dependencies require a root Daytona sandbox user.",
            }
            raise BrowserError(reason if reason in messages else "browser_setup_failed", messages.get(reason, "Pinned browser dependency installation failed or timed out. Inspect sandbox connectivity and package-manager availability before retrying setup."))
        if not dependencies_ready(sandbox):
            raise BrowserError("browser_setup_incomplete", "The installer finished but pinned browser dependencies are not ready.")
        return {"ready": True, "changed": True, "playwright_version": PLAYWRIGHT_VERSION}
    finally:
        # The only removed tree is this invocation's validated random staging
        # directory. Browser profiles, recordings and dependencies are retained.
        try:
            _checked_exec(sandbox, ["rm", "-rf", "--", staging], timeout=30)
        except Exception:
            pass


def open_browser(sandbox, request: dict) -> dict:
    from daytona import SessionExecuteRequest

    session_id = owned_id(request.get("session_id"), "bs_")
    preset = request.get("preset")
    if preset not in ("phone", "laptop"):
        raise BrowserError("browser_invalid_preset", "The browser preset must be phone or laptop.")
    root = root_for(session_id)
    if not dependencies_ready(sandbox):
        raise BrowserError("browser_dependencies_missing", "This sandbox needs pinned browser dependencies. Run `repobox browser setup -e ENV` for this environment, then open the browser again.")
    prepared = sandbox.process.exec(
        shlex.join(["python3", "-c", PREPARE_ROOT, REMOTE_BASE, root]),
        timeout=60,
    )
    if getattr(prepared, "exit_code", None) != 0:
        reason = str(getattr(prepared, "result", "") or "").strip()
        if reason == "browser_session_exists":
            raise BrowserError(reason, "This session already has state. Inspect it or choose a new session ID.")
        if reason == "browser_directory_unsafe":
            raise BrowserError(reason, "The sandbox browser directory is not an owned regular directory.")
        raise BrowserError("browser_transport_failed", "The private browser session directory could not be created.")
    _upload_bytes(sandbox, _worker_source("worker.cjs"), f"{root}/worker.cjs")
    _upload_bytes(sandbox, SOCKET_CLIENT.encode(), f"{root}/socket-client.py")
    remote_id = remote_session(session_id)
    sandbox.process.create_session(remote_id)
    try:
        argv = [
            "env", f"NODE_PATH={DEPENDENCY_ROOT}/node_modules",
            f"PLAYWRIGHT_BROWSERS_PATH={DEPENDENCY_ROOT}/browsers",
            "node", f"{root}/worker.cjs", "--root", root,
            "--session", session_id, "--preset", preset,
        ]
        started = sandbox.process.execute_session_command(
            remote_id, SessionExecuteRequest(command=shlex.join(["python3", "-c", LOCKED_WORKER, DEPENDENCY_ROOT, *argv]), run_async=True),
        )
        command_id = getattr(started, "cmd_id", None) or getattr(started, "id", None)
        if not command_id:
            raise BrowserError("browser_start_unconfirmed", "Daytona started no identifiable browser command.")
        _upload_bytes(sandbox, json.dumps({"session_id": session_id, "command_id": str(command_id)}).encode(), f"{root}/transport.json")
        status = worker_request(sandbox, session_id, {"method": "status"}, wait=45)
        if status.get("session_id") != session_id or status.get("preset") != preset or status.get("status") != "ready":
            raise BrowserError("browser_protocol_invalid", "The browser worker did not confirm the requested session and layout.")
        return {**status, "remote_session_id": remote_id, "remote_command_id": str(command_id)}
    except Exception:
        try:
            sandbox.process.delete_session(remote_id)
        except Exception:
            pass
        raise


def fetch_artifact(sandbox, request: dict) -> dict:
    session_id = owned_id(request.get("session_id"), "bs_")
    run_id = owned_id(request.get("run_id"), "ev_")
    filename = artifact_filename(request.get("filename"))
    destination = request.get("destination")
    if not isinstance(destination, str) or not os.path.isabs(destination):
        raise BrowserError("browser_invalid_destination", "Artifact destination must be an absolute local path.")
    remote_path = f"{root_for(session_id)}/runs/{run_id}/{filename}"
    raw = _checked_exec(sandbox, [
        "python3", "-c", VERIFY_ARTIFACT, REMOTE_BASE,
        session_id, run_id, filename, str(MAX_ARTIFACT_BYTES),
    ], timeout=120)
    try:
        metadata = json.loads(raw)
        expected_size = metadata["size_bytes"]
        expected_hash = metadata["sha256"]
        if type(expected_size) is not int or not 0 <= expected_size <= MAX_ARTIFACT_BYTES:
            raise ValueError()
        if not isinstance(expected_hash, str) or not re.fullmatch(r"[0-9a-f]{64}", expected_hash):
            raise ValueError()
    except (ValueError, KeyError, TypeError):
        raise BrowserError("browser_artifact_invalid", "The sandbox did not provide valid artifact metadata.") from None
    parent = Path(destination).parent
    if not parent.is_dir() or Path(destination).exists() or Path(destination).is_symlink():
        raise BrowserError("browser_invalid_destination", "Use a new artifact filename in an existing local directory.")
    descriptor, partial = tempfile.mkstemp(prefix=".repobox-browser-", suffix=".part", dir=parent)
    os.close(descriptor)
    try:
        # Daytona's overload dispatcher is *args-only despite the annotated
        # overloads: timeout must be the third positional argument.
        sandbox.fs.download_file(remote_path, partial, 300)
        observed_hash = hashlib.sha256()
        observed_size = 0
        with open(partial, "rb") as downloaded:
            for block in iter(lambda: downloaded.read(1024 * 1024), b""):
                observed_size += len(block)
                if observed_size > MAX_ARTIFACT_BYTES:
                    raise BrowserError("browser_artifact_invalid", "The downloaded artifact exceeds 512 MiB.")
                observed_hash.update(block)
        if observed_size != expected_size or observed_hash.hexdigest() != expected_hash:
            raise BrowserError("browser_artifact_mismatch", "The artifact changed or was truncated during download; the local partial file was removed.")
        # Link gives no-overwrite publication even if another writer claimed
        # the destination after the preflight check. Both paths share a volume.
        os.link(partial, destination)
    finally:
        os.unlink(partial)
    return {
        "session_id": session_id, "run_id": run_id, "filename": filename,
        "path": destination, "sha256": expected_hash, "size_bytes": expected_size,
    }


def close_browser(sandbox, request: dict) -> dict:
    session_id = owned_id(request.get("session_id"), "bs_")
    try:
        data = worker_request(sandbox, session_id, {"method": "close"})
    except BrowserError as error:
        if error.code not in ("browser_session_unavailable", "browser_action_outcome_unknown", "browser_transport_failed"):
            raise
        state = worker_state(sandbox, session_id)
        if state not in ("exited", "absent"):
            raise
        data = {"session_id": session_id, "status": "closed", "worker_state": state}
        if state == "absent":
            return data
    try:
        sandbox.process.delete_session(remote_session(session_id))
    except Exception as error:
        if not _looks_absent(error):
            raise
    return data


def make_verbs(*, get_sandbox, repobox_state, result):
    def wrap(operation):
        def invoke(daytona, request):
            try:
                sandbox_id = request.get("sandbox_id")
                if not isinstance(sandbox_id, str) or not sandbox_id.strip():
                    raise BrowserError("browser_invalid_sandbox", "An existing sandbox ID is required.")
                sandbox = get_sandbox(daytona, sandbox_id)
                if sandbox is None:
                    raise BrowserError("browser_sandbox_absent", "The recorded sandbox no longer exists.")
                if repobox_state(sandbox.state) != "running":
                    raise BrowserError("browser_sandbox_stopped", "Resume the recorded Daytona stack before using its browser.")
                result(operation(sandbox, request))
            except BrowserError as error:
                result({"browser_error": {"code": error.code, "message": str(error)}})
            except Exception as error:
                # SDK exception text can include request content or credentials.
                result({"browser_error": {"code": "browser_transport_failed", "message": f"The browser transport failed ({type(error).__name__}). Inspect the session before retrying."}})
        return invoke

    return {
        "browser_setup": wrap(setup_browser),
        "browser_open": wrap(open_browser),
        "browser_request": wrap(request_browser),
        "browser_fetch": wrap(fetch_artifact),
        "browser_close": wrap(close_browser),
    }
