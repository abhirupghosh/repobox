"""Offline HTTP-wire contract against the installed Daytona SDK.

Run with: uv run --with daytona python tests/browser_sdk_download.py
No account, sandbox, credentials or external HTTP requests are used.
"""
import importlib.util
import json
from pathlib import Path
import shlex
import subprocess
import tempfile
import types
import unittest
import uuid
from unittest.mock import patch

import httpx
from daytona._sync.filesystem import FileSystem


SOURCE = Path(__file__).parents[1] / "python/browser_sidecar.py"
spec = importlib.util.spec_from_file_location("browser_sidecar", SOURCE)
browser = importlib.util.module_from_spec(spec)
spec.loader.exec_module(browser)


class DownloadSdkTests(unittest.TestCase):
    def test_real_sdk_streams_to_existing_private_partial_with_bounded_timeout(self):
        with tempfile.TemporaryDirectory(prefix="rb-sdk-") as directory:
            base = Path(directory).resolve() / "remote"
            base.mkdir(mode=0o700)
            session = "bs_" + str(uuid.uuid4())
            run = "ev_" + str(uuid.uuid4())
            root = base / session
            root.mkdir(mode=0o700)
            artifact = root / "runs" / run / "screen.png"
            artifact.parent.mkdir(parents=True)
            content = b"binary capture\x00\xff" * 4096
            artifact.write_bytes(content)
            destination = Path(directory) / "download.png"
            observed = []

            def serialize(**arguments):
                self.assertEqual(arguments["download_files"].paths, [str(artifact)])
                return "POST", "https://sandbox.invalid/files/download", {}, {"paths": [str(artifact)]}

            def wire(request):
                observed.append(request)
                self.assertEqual(json.loads(request.content)["paths"], [str(artifact)])
                self.assertEqual(request.extensions["timeout"]["read"], 300)
                partials = list(destination.parent.glob(".repobox-browser-*.part"))
                self.assertEqual(len(partials), 1)
                self.assertEqual(partials[0].stat().st_mode & 0o777, 0o600)
                boundary = b"repobox-download-test"
                payload = b"--" + boundary + b'\r\nContent-Disposition: form-data; name="file"; filename="' + str(artifact).encode() + b'"\r\nContent-Type: application/octet-stream\r\n\r\n' + content + b"\r\n--" + boundary + b"--\r\n"
                return httpx.Response(200, headers={"Content-Type": "multipart/form-data; boundary=repobox-download-test"}, content=payload)

            def remote_exec(command, timeout):
                completed = subprocess.run(shlex.split(command), capture_output=True, text=True, timeout=timeout)
                return types.SimpleNamespace(exit_code=completed.returncode, result=completed.stdout)

            with httpx.Client(transport=httpx.MockTransport(wire)) as client:
                sdk = FileSystem(types.SimpleNamespace(_download_files_serialize=serialize), client)
                sandbox = types.SimpleNamespace(fs=sdk, process=types.SimpleNamespace(exec=remote_exec))
                with patch.object(browser, "REMOTE_BASE", str(base)):
                    result = browser.fetch_artifact(sandbox, {"session_id": session, "run_id": run, "filename": artifact.name, "destination": str(destination)})
            self.assertEqual(len(observed), 1)
            self.assertEqual(destination.read_bytes(), content)
            self.assertEqual(result["size_bytes"], len(content))
            self.assertEqual(list(destination.parent.glob(".repobox-browser-*.part")), [])


if __name__ == "__main__":
    unittest.main()
