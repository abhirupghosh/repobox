"""Offline contract tests with real Unix sockets and file transfers."""
import base64
import contextlib
import fcntl
import io
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import types
import unittest
import uuid
from unittest.mock import patch


SOURCE = Path(__file__).parents[1] / "python/browser_sidecar.py"
spec = importlib.util.spec_from_file_location("browser_sidecar", SOURCE)
browser = importlib.util.module_from_spec(spec)
spec.loader.exec_module(browser)


class Worker:
    def __init__(self, root, session_id, preset):
        self.root = Path(root)
        self.session_id = session_id
        self.preset = preset
        self.requests = []
        self.stopped = threading.Event()
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.listener.bind(str(self.root / "control.sock"))
        self.listener.listen()
        self.listener.settimeout(0.1)
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def serve(self):
        while not self.stopped.is_set():
            try:
                connection, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with connection:
                reader = connection.makefile("rb")
                line = reader.readline()
                reader.close()
                if not line:
                    continue
                request = json.loads(line)
                self.requests.append(request)
                # The private request is already removed before the worker sees it.
                assert not list((self.root / "requests").glob("*.json"))
                if request["method"] == "refuse":
                    response = {"ok": False, "error": {"code": "browser_recording_active", "message": "Stop recording first"}}
                else:
                    response = {"ok": True, "data": {
                        "session_id": self.session_id, "preset": self.preset,
                        "status": "ready", "method": request["method"],
                    }}
                connection.sendall(json.dumps(response).encode() + b"\n")

    def stop(self):
        self.stopped.set()
        self.thread.join(timeout=2)
        self.listener.close()


class Process:
    def __init__(self, owner):
        self.owner = owner
        self.created = []
        self.deleted = []
        self.commands = []
        self.workers = {}
        self.missing_command_id = False
        self.observed_exit = None
        self.inspect_error = None
        self.dependencies_ready = True
        self.installs = []

    def exec(self, command, timeout):
        self.commands.append(command)
        argv = shlex.split(command)
        if argv[:3] == ["python3", "-c", browser.DEPENDENCY_PROBE]:
            return types.SimpleNamespace(exit_code=0 if self.dependencies_ready else 3, result="ready")
        if argv[:3] == ["python3", "-c", browser.INSTALL_DEPENDENCIES]:
            staging = Path(argv[4])
            package = json.loads((staging / "package.json").read_text())
            lock = json.loads((staging / "package-lock.json").read_text())
            assert package["dependencies"]["playwright"] == "1.60.0"
            assert lock["packages"]["node_modules/playwright"]["version"] == "1.60.0"
            self.installs.append(str(staging))
            self.dependencies_ready = True
            return types.SimpleNamespace(exit_code=0, result="ready")
        if argv[:3] == ["python3", "-c", browser.PREPARE_ROOT]:
            root = Path(argv[4])
            if root.exists():
                return types.SimpleNamespace(exit_code=5, result="browser_session_exists")
            root.mkdir(parents=True, mode=0o700)
            (root / "requests").mkdir(mode=0o700)
            return types.SimpleNamespace(exit_code=0, result="ready")
        result = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
        return types.SimpleNamespace(exit_code=result.returncode, result=result.stdout)

    def create_session(self, session_id):
        assert session_id not in self.created
        self.created.append(session_id)

    def execute_session_command(self, session_id, request):
        assert request.run_async
        self.commands.append(request.command)
        argv = shlex.split(request.command)
        root = argv[argv.index("--root") + 1]
        session = argv[argv.index("--session") + 1]
        preset = argv[argv.index("--preset") + 1]
        self.workers[session_id] = Worker(root, session, preset)
        return types.SimpleNamespace(cmd_id=None if self.missing_command_id else "command-1")

    def get_session(self, session_id):
        if self.inspect_error:
            raise self.inspect_error
        if session_id in self.deleted:
            error = RuntimeError("missing exact session")
            error.status_code = 404
            raise error
        return types.SimpleNamespace(id=session_id)

    def get_session_command(self, session_id, command_id):
        assert command_id == "command-1"
        return types.SimpleNamespace(exit_code=self.observed_exit)

    def delete_session(self, session_id):
        self.deleted.append(session_id)
        self.workers[session_id].stop()


class Files:
    def __init__(self):
        self.uploads = []
        self.corrupt_download = False

    def upload_file(self, source, destination, timeout):
        assert stat.S_IMODE(os.stat(source).st_mode) == 0o600
        self.uploads.append(destination)
        shutil.copyfile(source, destination)

    def download_file(self, *args):
        # Match the SDK implementation, whose overload dispatcher rejects
        # timeout= even though the published overload annotations accept it.
        source, destination, timeout = args
        assert timeout == 300
        shutil.copyfile(source, destination)
        if self.corrupt_download:
            Path(destination).write_bytes(b"corrupted")


class BrowserTransportTests(unittest.TestCase):
    def setUp(self):
        # Ignore long host TMPDIR paths and resolve /tmp -> /private/tmp on
        # macOS: these fixtures model canonical paths inside the Linux sandbox.
        self.directory = tempfile.TemporaryDirectory(prefix="rb-", dir=Path("/tmp").resolve())
        self.base = Path(self.directory.name) / "b"
        self.base.mkdir(mode=0o700)
        self.root_patch = patch.object(browser, "REMOTE_BASE", str(self.base))
        self.root_patch.start()
        self.sdk_patch = patch.dict(sys.modules, {
            "daytona": types.SimpleNamespace(SessionExecuteRequest=lambda **values: types.SimpleNamespace(**values)),
        })
        self.sdk_patch.start()
        self.sandbox = types.SimpleNamespace(fs=Files(), state="started")
        self.sandbox.process = Process(self.sandbox)
        self.session_id = "bs_" + str(uuid.uuid4())

    def tearDown(self):
        for worker in self.sandbox.process.workers.values():
            worker.stop()
        self.sdk_patch.stop()
        self.root_patch.stop()
        self.directory.cleanup()

    def open(self):
        with patch.object(browser, "_worker_source", return_value=b"// test worker"):
            return browser.open_browser(self.sandbox, {"session_id": self.session_id, "preset": "phone"})

    def test_session_survives_separate_requests_and_closes_only_when_requested(self):
        opened = self.open()
        self.assertEqual(opened["remote_session_id"], browser.remote_session(self.session_id))
        self.assertEqual(opened["remote_command_id"], "command-1")
        self.assertEqual(self.sandbox.process.deleted, [])
        for _ in range(2):
            status = browser.worker_request(self.sandbox, self.session_id, {"method": "status"})
            self.assertEqual(status["session_id"], self.session_id)
        self.assertEqual(len(self.sandbox.process.created), 1)
        browser.close_browser(self.sandbox, {"session_id": self.session_id})
        self.assertEqual(self.sandbox.process.deleted, [opened["remote_session_id"]])

    def test_secret_payload_never_enters_remote_command_or_survives_request(self):
        self.open()
        secret = "sensitive `touch /tmp/no` $(false) '\nquoted"
        browser.worker_request(self.sandbox, self.session_id, {"method": "action", "text": secret})
        self.assertTrue(all(secret not in command for command in self.sandbox.process.commands))
        worker = next(iter(self.sandbox.process.workers.values()))
        self.assertEqual(worker.requests[-1]["text"], secret)
        self.assertEqual(list((Path(browser.root_for(self.session_id)) / "requests").iterdir()), [])

    def test_missing_dependencies_never_install_implicitly_on_open(self):
        self.sandbox.process.dependencies_ready = False
        with self.assertRaises(browser.BrowserError) as refusal:
            self.open()
        self.assertEqual(refusal.exception.code, "browser_dependencies_missing")
        self.assertIn("repobox browser setup", str(refusal.exception))
        self.assertEqual(self.sandbox.process.installs, [])
        self.assertEqual(self.sandbox.process.created, [])
        self.assertEqual(self.sandbox.fs.uploads, [])

    def test_explicit_setup_uses_packaged_pins_then_is_idempotent(self):
        self.sandbox.process.dependencies_ready = False
        dependencies = str(Path(self.directory.name) / "dependencies")
        with patch.object(browser, "DEPENDENCY_ROOT", dependencies):
            installed = browser.setup_browser(self.sandbox, {})
            unchanged = browser.setup_browser(self.sandbox, {})
        self.assertTrue(installed["ready"])
        self.assertTrue(installed["changed"])
        self.assertFalse(unchanged["changed"])
        self.assertEqual(len(self.sandbox.process.installs), 1)
        self.assertFalse(Path(self.sandbox.process.installs[0]).exists())
        self.assertEqual(self.sandbox.process.created, [])

    def test_setup_refuses_dependency_changes_while_owned_worker_is_alive(self):
        self.open()
        self.sandbox.process.dependencies_ready = False
        with patch.object(browser, "DEPENDENCY_ROOT", str(Path(self.directory.name) / "dependencies")):
            with self.assertRaises(browser.BrowserError) as refusal:
                browser.setup_browser(self.sandbox, {})
        self.assertEqual(refusal.exception.code, "browser_setup_active_session")
        self.assertEqual(self.sandbox.process.installs, [])
        self.assertEqual(self.sandbox.process.deleted, [])

    def test_setup_refuses_symlinked_dependency_root(self):
        self.sandbox.process.dependencies_ready = False
        dependencies = Path(self.directory.name) / "dependencies"
        dependencies.symlink_to(self.base, target_is_directory=True)
        with patch.object(browser, "DEPENDENCY_ROOT", str(dependencies)):
            with self.assertRaises(browser.BrowserError) as refusal:
                browser.setup_browser(self.sandbox, {})
        self.assertEqual(refusal.exception.code, "browser_setup_directory_unsafe")
        self.assertEqual(self.sandbox.process.installs, [])

    def installer_fixture(self):
        dependencies = Path(self.directory.name) / "installer"
        dependencies.mkdir(mode=0o700)
        staging = dependencies / "staging"
        staging.mkdir(mode=0o700)
        for name in ("package.json", "package-lock.json"):
            (staging / name).write_bytes(browser._worker_source(name))
        return dependencies, staging

    def test_installer_uses_distinct_empty_private_npm_configs(self):
        dependencies, staging = self.installer_fixture()
        observed = []
        def run(arguments, **options):
            environment = options["env"]
            user = Path(environment["NPM_CONFIG_USERCONFIG"])
            global_config = Path(environment["NPM_CONFIG_GLOBALCONFIG"])
            self.assertNotEqual(user, global_config)
            for config in (user, global_config):
                self.assertEqual(config.read_bytes(), b"")
                self.assertEqual(stat.S_IMODE(config.stat().st_mode), 0o600)
            observed.append(arguments)
        output = io.StringIO()
        with patch.object(sys, "argv", ["installer", str(dependencies), str(staging), "1.60.0"]), patch.object(shutil, "which", return_value="/test/tool"), patch.object(subprocess, "run", side_effect=run), contextlib.redirect_stdout(output):
            exec(browser.INSTALL_DEPENDENCIES, {})
        self.assertEqual(observed[0][:2], ["npm", "ci"])
        self.assertEqual(observed[1][-3:], ["install", "--with-deps", "chromium"])
        self.assertEqual(output.getvalue().strip(), "ready")

    def test_installer_failure_names_the_phase_without_echoing_package_logs(self):
        dependencies, staging = self.installer_fixture()
        output = io.StringIO()
        with patch.object(sys, "argv", ["installer", str(dependencies), str(staging), "1.60.0"]), patch.object(shutil, "which", return_value="/test/tool"), patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(1, "npm", stderr="sensitive package log")), contextlib.redirect_stdout(output):
            with self.assertRaises(SystemExit):
                exec(browser.INSTALL_DEPENDENCIES, {})
        self.assertEqual(output.getvalue().strip(), "browser_setup_npm_failed")

    def test_worker_dependency_lease_survives_exec_and_blocks_installer(self):
        dependencies = Path(self.directory.name) / "lease"
        dependencies.mkdir(mode=0o700)
        code = "import sys; print('ready',flush=True); sys.stdin.read()"
        executable = ["node", "-e", "process.stdin.resume();console.log('ready')"] if shutil.which("node") else [sys.executable, "-c", code]
        child = subprocess.Popen([sys.executable, "-c", browser.LOCKED_WORKER, str(dependencies), *executable], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        try:
            self.assertEqual(child.stdout.readline().strip(), "ready")
            with open(dependencies / ".setup.lock", "rb") as lock:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        finally:
            child.communicate(timeout=5)
        with open(dependencies / ".setup.lock", "rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_missing_command_identity_cleans_only_the_new_session(self):
        self.sandbox.process.missing_command_id = True
        with self.assertRaises(browser.BrowserError) as refusal:
            self.open()
        self.assertEqual(refusal.exception.code, "browser_start_unconfirmed")
        self.assertEqual(self.sandbox.process.deleted, [browser.remote_session(self.session_id)])

    def test_existing_session_is_not_replaced_or_killed(self):
        self.open()
        with self.assertRaises(browser.BrowserError) as refusal:
            self.open()
        self.assertEqual(refusal.exception.code, "browser_session_exists")
        self.assertEqual(self.sandbox.process.deleted, [])

    def test_worker_refusal_preserves_the_session(self):
        self.open()
        with self.assertRaises(browser.BrowserError) as refusal:
            browser.worker_request(self.sandbox, self.session_id, {"method": "refuse"})
        self.assertEqual(refusal.exception.code, "browser_recording_active")
        self.assertEqual(self.sandbox.process.deleted, [])

    def test_invalid_identifiers_and_traversal_fail_before_contact(self):
        for value in ("../other", "bs_../../etc", self.session_id + "/extra"):
            with self.assertRaises(browser.BrowserError):
                browser.root_for(value)
        for name in ("../profile", "/etc/passwd", "a/b.png", ".cookie"):
            with self.assertRaises(browser.BrowserError):
                browser.artifact_filename(name)
        self.assertEqual(self.sandbox.process.commands, [])

    def artifact(self):
        run_id = "ev_" + str(uuid.uuid4())
        session = Path(browser.root_for(self.session_id))
        session.mkdir(mode=0o700, exist_ok=True)
        run = session / "runs" / run_id
        run.mkdir(parents=True)
        artifact = run / "screen.png"
        artifact.write_bytes(b"synthetic PNG artifact")
        return {"session_id": self.session_id, "run_id": run_id, "filename": artifact.name,
                "destination": str(Path(self.directory.name) / "download.png")}, artifact

    def test_streamed_artifact_is_verified_without_overwriting_destination(self):
        request, artifact = self.artifact()
        result = browser.fetch_artifact(self.sandbox, request)
        self.assertEqual(Path(result["path"]).read_bytes(), artifact.read_bytes())
        self.assertEqual(result["size_bytes"], len(artifact.read_bytes()))
        with self.assertRaises(browser.BrowserError):
            browser.fetch_artifact(self.sandbox, request)
        self.assertEqual(list(Path(self.directory.name).glob("*.part")), [])

    def test_corrupt_download_is_removed_and_never_published(self):
        request, _ = self.artifact()
        self.sandbox.fs.corrupt_download = True
        with self.assertRaises(browser.BrowserError) as refusal:
            browser.fetch_artifact(self.sandbox, request)
        self.assertEqual(refusal.exception.code, "browser_artifact_mismatch")
        self.assertFalse(Path(request["destination"]).exists())
        self.assertEqual(list(Path(self.directory.name).glob("*.part")), [])

    def stopped_manifest(self, status="recording"):
        self.open()
        worker = next(iter(self.sandbox.process.workers.values()))
        worker.stop()
        run_id = "ev_" + str(uuid.uuid4())
        run = Path(browser.root_for(self.session_id)) / "runs" / run_id
        run.mkdir(parents=True, mode=0o700)
        manifest = {"schema_version": 1, "id": run_id, "session_id": self.session_id,
                    "status": status, "artifacts": []}
        (run / "manifest.json").write_text(json.dumps(manifest))
        return run, manifest

    def recover(self, manifest, method="record.stop"):
        return browser.request_browser(self.sandbox, {"session_id": self.session_id,
            "request": {"method": method, "run_id": manifest["id"]}})

    def test_exited_worker_marks_recording_incomplete_and_does_not_replay_stop(self):
        run, manifest = self.stopped_manifest()
        self.sandbox.process.observed_exit = 1
        recovered = self.recover(manifest)
        self.assertEqual(recovered["status"], "incomplete")
        self.assertEqual(recovered["stop_reason"], "browser_worker_exited")
        self.assertEqual(json.loads((run / "manifest.json").read_text()), recovered)
        self.assertEqual(len(next(iter(self.sandbox.process.workers.values())).requests), 1)
        self.assertEqual(self.sandbox.process.deleted, [])

    @unittest.skipUnless(shutil.which("ffprobe"), "ffprobe needed for recovered media validation")
    def test_recovery_retains_only_valid_artifacts(self):
        run, manifest = self.stopped_manifest("complete")
        image = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=")
        (run / "screen.png").write_bytes(image)
        good = {"id": "image_" + str(uuid.uuid4()), "kind": "image", "filename": "screen.png",
                "sha256": hashlib.sha256(image).hexdigest(), "bytes": len(image), "width": 1, "height": 1}
        manifest["artifacts"] = [good, {**good, "filename": "../outside.png"}]
        (run / "manifest.json").write_text(json.dumps(manifest))
        self.sandbox.process.observed_exit = 0
        recovered = self.recover(manifest, "record.view")
        self.assertEqual(recovered["status"], "incomplete")
        self.assertEqual(recovered["artifacts"], [good])

    def test_unobserved_start_recovers_as_incomplete_without_creating_files(self):
        run, manifest = self.stopped_manifest()
        (run / "manifest.json").unlink()
        run.rmdir()
        self.sandbox.process.observed_exit = 1
        recovered = self.recover(manifest)
        self.assertEqual(recovered["id"], manifest["id"])
        self.assertEqual(recovered["session_id"], self.session_id)
        self.assertEqual(recovered["status"], "incomplete")
        self.assertEqual(recovered["artifacts"], [])
        self.assertEqual(recovered["stop_reason"], "start_not_observed")
        self.assertFalse(run.exists())

    def test_recovery_probe_timeout_preserves_manifest_and_artifacts(self):
        run, manifest = self.stopped_manifest()
        content = b"original artifact"
        (run / "screen.png").write_bytes(content)
        manifest["artifacts"] = [{"kind":"image", "filename":"screen.png", "sha256":hashlib.sha256(content).hexdigest(), "bytes":len(content), "width":1, "height":1}]
        manifest_file = run / "manifest.json"
        manifest_file.write_text(json.dumps(manifest))
        original = manifest_file.read_bytes()
        output = io.StringIO()
        arguments = ["recover", browser.root_for(self.session_id), self.session_id, manifest["id"], str(browser.MAX_ARTIFACT_BYTES)]
        for failure, expected in ((subprocess.TimeoutExpired("ffprobe", 10), 12), (subprocess.CalledProcessError(1, "ffprobe"), 13)):
            with patch.object(sys, "argv", arguments), patch.object(subprocess, "run", side_effect=failure), contextlib.redirect_stdout(output):
                with self.assertRaises(SystemExit) as stopped:
                    exec(browser.RECOVER_MANIFEST, {})
            self.assertEqual(stopped.exception.code, expected)
            self.assertEqual(manifest_file.read_bytes(), original)
            self.assertEqual((run / "screen.png").read_bytes(), content)

    def test_missing_socket_does_not_prove_worker_exited(self):
        run, manifest = self.stopped_manifest()
        for error in (None, RuntimeError("inspection unavailable")):
            self.sandbox.process.inspect_error = error
            with self.assertRaises(browser.BrowserError) as refusal:
                self.recover(manifest)
            self.assertEqual(refusal.exception.code, "browser_session_unavailable")
            self.assertEqual(json.loads((run / "manifest.json").read_text())["status"], "recording")
            with self.assertRaises(browser.BrowserError):
                browser.close_browser(self.sandbox, {"session_id": self.session_id})
            self.assertEqual(self.sandbox.process.deleted, [])

    def test_exited_worker_close_is_idempotent_and_preserves_evidence(self):
        run, _ = self.stopped_manifest()
        self.sandbox.process.observed_exit = 1
        first = browser.close_browser(self.sandbox, {"session_id": self.session_id})
        second = browser.close_browser(self.sandbox, {"session_id": self.session_id})
        self.assertEqual(first["worker_state"], "exited")
        self.assertEqual(second["worker_state"], "absent")
        self.assertEqual(self.sandbox.process.deleted, [browser.remote_session(self.session_id)])
        self.assertTrue((run / "manifest.json").is_file())

    def test_session_root_symlink_is_refused_before_secret_upload(self):
        self.open()
        root = Path(browser.root_for(self.session_id))
        moved = root.with_name(root.name + "-moved")
        root.rename(moved)
        root.symlink_to(moved, target_is_directory=True)
        uploads = len(self.sandbox.fs.uploads)
        with self.assertRaises(browser.BrowserError):
            browser.worker_request(self.sandbox, self.session_id, {"method": "action", "text": "sensitive"})
        self.assertEqual(len(self.sandbox.fs.uploads), uploads)

    def test_artifact_symlink_is_refused(self):
        request, artifact = self.artifact()
        target = Path(self.directory.name) / "outside"
        target.write_bytes(b"not an artifact")
        artifact.unlink()
        artifact.symlink_to(target)
        with self.assertRaises(browser.BrowserError):
            browser.fetch_artifact(self.sandbox, request)
        self.assertFalse(Path(request["destination"]).exists())


@unittest.skipUnless((SOURCE.parents[1] / "image/build.sh").is_file(), "image sources excluded from published crate")
class ImageContextTests(unittest.TestCase):
    def test_build_and_publish_stage_only_pinned_dependency_inputs(self):
        image = SOURCE.parents[1] / "image"
        with tempfile.TemporaryDirectory(prefix="rb-image-") as temporary:
            root = Path(temporary)
            shim = root / "bin"
            shim.mkdir()
            receipt = root / "context.txt"
            program = """#!/usr/bin/env python3
import json, os, pathlib, sys
if pathlib.Path(sys.argv[0]).name == 'docker':
    if sys.argv[1] != 'build':
        if sys.argv[1] == 'run':
            sys.stdin.read()
        sys.exit(0)
    context = pathlib.Path(sys.argv[-1])
else:
    sys.stdin.read()
    context = pathlib.Path.cwd()
files = sorted(str(path.relative_to(context)) for path in context.rglob('*') if path.is_file())
assert files == ['Dockerfile', 'browser/package-lock.json', 'browser/package.json'], files
assert json.loads((context / 'browser/package.json').read_text())['dependencies']['playwright'] == '1.60.0'
pathlib.Path(os.environ['BROWSER_IMAGE_TEST_RECEIPT']).write_text(str(context))
"""
            for name in ("docker", "uv"):
                command = shim / name
                command.write_text(program)
                command.chmod(0o700)
            environment = {**os.environ, "PATH": str(shim) + os.pathsep + os.environ["PATH"],
                           "DAYTONA_API_KEY": "test-value-never-used", "BROWSER_IMAGE_TEST_RECEIPT": str(receipt)}
            for script, arguments in (("build.sh", []), ("publish.sh", ["--skip-local"])):
                completed = subprocess.run(["bash", str(image / script), *arguments], env=environment, capture_output=True, text=True, timeout=15)
                self.assertEqual(completed.returncode, 0, completed.stderr)
                self.assertFalse(Path(receipt.read_text()).exists(), "temporary build context leaked")


if __name__ == "__main__":
    unittest.main()
