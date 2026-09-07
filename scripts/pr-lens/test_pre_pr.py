"""Offline regression tests for the shell gate; the renderer boundary is stubbed."""

import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[2]


class PrePrGateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git("init", "-b", "main")
        self.git("config", "user.name", "Gate Test")
        self.git("config", "user.email", "gate@example.invalid")
        for relative in (
            "scripts/pr-lens-pre-pr.sh",
            "scripts/pr-lens/package.json",
            "scripts/pr-lens/package-lock.json",
            ".github/pr-lens.yml",
        ):
            dest = self.repo / relative
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(SOURCE / relative, dest)
        (self.repo / ".gitignore").write_text(".pr-lens/\nnode_modules/\n")
        self.git("add", ".")
        self.git("commit", "-m", "base")
        self.base = self.git("rev-parse", "HEAD")
        self.remote = self.root / "remote.git"
        subprocess.run(
            ["git", "clone", "--bare", str(self.repo), str(self.remote)],
            check=True, capture_output=True,
        )
        self.git("remote", "add", "origin", str(self.remote))
        self.git("fetch", "origin")
        self.git("checkout", "-b", "feature")
        (self.repo / "change.txt").write_text("change\n")
        self.git("add", ".")
        self.git("commit", "-m", "change")
        self.head = self.git("rev-parse", "HEAD")
        (self.repo / ".pr-lens").mkdir()
        self.graph = self.repo / ".pr-lens/graph.json"
        self.write_graph()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.calls = self.root / "calls"
        npm = self.bin / "npm"
        npm.write_text('''#!/bin/sh
printf '%s\\n' "$*" >> "$GATE_CALLS"
mkdir -p scripts/pr-lens/node_modules/.bin
cat > scripts/pr-lens/node_modules/.bin/pr-lens <<'CLI'
#!/bin/sh
printf '%s\\n' "$1" >> "$GATE_CALLS"
if [ "$1" = validate ] && [ "${GATE_VALIDATION_FAIL:-}" = 1 ]; then exit 1; fi
CLI
chmod +x scripts/pr-lens/node_modules/.bin/pr-lens
''')
        npm.chmod(0o755)
        self.env = {
            **os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}",
            "GATE_CALLS": str(self.calls),
        }

    def git(self, *args):
        return subprocess.check_output(
            ["git", *args], cwd=self.repo, text=True, stderr=subprocess.DEVNULL
        ).strip()

    def write_graph(self, base=None, head=None):
        self.graph.write_text(json.dumps({"provenance": {
            "base": {"sha": base or self.base}, "head": {"sha": head or self.head}
        }}))

    def run_gate(self, base="origin/main"):
        return subprocess.run(
            ["bash", "scripts/pr-lens-pre-pr.sh", base],
            cwd=self.repo, env=self.env, text=True, capture_output=True, check=False,
        )

    def assert_rejected(self, expected):
        result = self.run_gate()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(expected, result.stderr)
        self.assertFalse(self.calls.exists(), "Rejected evidence must not install or render")

    def test_clean_provenance_installs_locked_cli_then_validates_and_renders(self):
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls.read_text().splitlines(), [
            "ci --prefix scripts/pr-lens --ignore-scripts --no-audit --no-fund",
            "validate", "render",
        ])

    def test_modified_tracked_file_is_rejected(self):
        (self.repo / "change.txt").write_text("pending\n")
        self.assert_rejected("working tree must be clean")

    def test_staged_file_is_rejected(self):
        (self.repo / "change.txt").write_text("pending\n")
        self.git("add", "change.txt")
        self.assert_rejected("working tree must be clean")

    def test_untracked_file_is_rejected(self):
        (self.repo / "new.txt").write_text("pending\n")
        self.assert_rejected("working tree must be clean")

    def test_stale_base_is_rejected(self):
        self.write_graph(base="0" * 40)
        self.assert_rejected("Stale graph provenance")

    def test_stale_head_is_rejected(self):
        self.write_graph(head="0" * 40)
        self.assert_rejected("Stale graph provenance")

    def test_remote_advance_refreshes_base_and_rejects_old_graph(self):
        # The target catches up to HEAD, so the real merge base moves.
        self.git("push", "origin", "HEAD:main")
        self.assert_rejected("Stale graph provenance")
        self.assertEqual(self.git("rev-parse", "origin/main"), self.head)

    def test_remote_head_alias_is_rejected(self):
        self.git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
        result = self.run_gate("origin/HEAD")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("remote HEAD alias", result.stderr)
        self.assertFalse(self.calls.exists())

    def test_local_branch_is_rejected(self):
        result = self.run_gate("main")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("remote branch", result.stderr)
        self.assertFalse(self.calls.exists())

    def test_unreachable_remote_fails_closed(self):
        self.git("remote", "set-url", "origin", str(self.root / "missing.git"))
        self.assert_rejected("does not appear to be a git repository")

    def test_invalid_graph_stops_before_render(self):
        self.env["GATE_VALIDATION_FAIL"] = "1"
        result = self.run_gate()
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("render", self.calls.read_text().splitlines())


if __name__ == "__main__":
    unittest.main()
