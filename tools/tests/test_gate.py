"""Synthetic git-repo tests for tools/gate hermeticity, clean export, and anti-false-green."""
# Spec: REQ-GATE-001, REQ-GATE-002, REQ-GATE-003

from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
TOOLS_SRC = REPO_ROOT / "tools"


def _git(cwd: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(cwd),
        "GIT_NO_REPLACE_OBJECTS": "1",
        "GIT_CONFIG_NOSYSTEM": "1",
        "LC_ALL": "C",
    }
    return subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=check,
        close_fds=True,
    )


def create_synthetic_repo(root: Path, *, test_body: str | None = None, manifest: dict | None = None) -> None:
    """Create a minimal committed git repository carrying the real tools/gate and tools/run-tests."""
    root.mkdir(parents=True, exist_ok=True)
    _git(root, "init", "-q", "-b", "main")
    _git(root, "config", "user.name", "Test Agent")
    _git(root, "config", "user.email", "agent@example.com")
    _git(root, "config", "commit.gpgsign", "false")

    (root / "tools").mkdir()
    # A worker started before an incoming tooling change still extracts only
    # _common and _cache with the new gate. Keep that launch path exercised.
    for name in ("_common.py", "_cache.py", "gate", "run-tests", "check-docs", "check-traceability"):
        dst = root / "tools" / name
        shutil.copy2(TOOLS_SRC / name, dst)
        if not name.endswith(".py"):
            dst.chmod(0o755)

    if manifest is None:
        manifest = {
            "schema": 1,
            "required": [
                {"name": "git", "probe": ["--version"]},
                {"name": "tar", "probe": ["--version"]},
                {"name": "python3", "probe": ["--version"]},
                {"name": "sh", "probe": ["-c", "echo ok"]},
                {"name": "bash", "probe": ["--version"]},
                {"name": "shellcheck", "probe": ["--version"]},
            ],
            "optional": [],
        }
    (root / "tools/host-tools.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    (root / "docs/engineering").mkdir(parents=True)
    (root / "docs/engineering/spec.md").write_text(
        "# Synthetic Spec\n\n- `REQ-SYN-001`: Synthetic invariant.\n",
        encoding="utf-8",
    )

    (root / "tests").mkdir()
    if test_body is None:
        test_body = (
            "# Spec: REQ-SYN-001\n"
            "import os, unittest\n"
            "class Smoke(unittest.TestCase):\n"
            "    def test_env_is_hermetic(self):\n"
            "        self.assertNotIn('CALLER_SECRET_VAR', os.environ)\n"
            "        self.assertEqual(os.listdir(os.environ['HOME']), [])\n"
            "        # Curated PATH has only symlinks\n"
            "        pdir = os.environ['PATH']\n"
            "        self.assertNotIn(':', pdir)\n"
            "        for entry in os.listdir(pdir):\n"
            "            self.assertTrue(os.path.islink(os.path.join(pdir, entry)))\n"
        )
    (root / "tests/test_smoke.py").write_text(test_body, encoding="utf-8")

    _git(root, "add", "-A")
    _git(root, "commit", "-q", "-m", "initial synthetic repo\n\nReview: 1 round — initial")


class GateTests(unittest.TestCase):
    def _run_gate(self, repo: Path, *args: str, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        env["CALLER_SECRET_VAR"] = "should-not-leak"
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [sys.executable, str(repo / "tools/gate"), "--repo", str(repo), *args],
            cwd=str(repo),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )

    def test_clean_export_hermetic_env_and_tree_pass_reuse(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            create_synthetic_repo(repo)
            tree = _git(repo, "rev-parse", "HEAD^{tree}").stdout.strip()

            # First cold run passes and writes gate-pass/<tree-hash>.
            r1 = self._run_gate(repo)
            self.assertEqual(r1.returncode, 0, r1.stdout + r1.stderr)
            self.assertIn("gate: PASS", r1.stdout)
            pass_file = repo / ".git/tze-cache/gate-pass" / tree
            self.assertTrue(pass_file.is_file())

            # Second run reuses tree-pass instantly.
            r2 = self._run_gate(repo)
            self.assertEqual(r2.returncode, 0, r2.stdout + r2.stderr)
            self.assertIn("REUSED tree-pass", r2.stdout)

            # --no-reuse bypasses reuse and executes fresh.
            r3 = self._run_gate(repo, "--no-reuse")
            self.assertEqual(r3.returncode, 0, r3.stdout + r3.stderr)
            self.assertNotIn("REUSED tree-pass", r3.stdout)
            self.assertIn("gate: PASS", r3.stdout)

            # Invalid --timeout-secs fails up front and NEVER poisons a clean commit as FLAKY!
            r_bad = self._run_gate(repo, "--timeout-secs", "999")
            self.assertEqual(r_bad.returncode, 1)
            self.assertIn("out of allowed gate range", r_bad.stderr)
            r_still_ok = self._run_gate(repo, "--no-reuse")
            self.assertEqual(r_still_ok.returncode, 0, r_still_ok.stdout + r_still_ok.stderr)

    def test_refuses_dirty_and_untracked_worktrees(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            create_synthetic_repo(repo)
            (repo / "untracked.txt").write_text("dirty\n", encoding="utf-8")
            res = self._run_gate(repo)
            self.assertEqual(res.returncode, 1)
            self.assertIn("dirty working tree", res.stderr)

    def test_refuses_submodules_in_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            create_synthetic_repo(repo)
            sub_dir = repo / "vendor/sub"
            sub_dir.mkdir(parents=True)
            _git(sub_dir, "init", "-q", "-b", "main")
            _git(sub_dir, "config", "user.name", "Sub")
            _git(sub_dir, "config", "user.email", "sub@example.com")
            _git(sub_dir, "config", "commit.gpgsign", "false")
            (sub_dir / "README.md").write_text("# Sub\n", encoding="utf-8")
            _git(sub_dir, "add", "README.md")
            _git(sub_dir, "commit", "-q", "-m", "sub")
            sub_oid = _git(sub_dir, "rev-parse", "HEAD").stdout.strip()
            _git(repo, "update-index", "--add", "--cacheinfo", f"160000,{sub_oid},vendor/sub")
            _git(repo, "commit", "-q", "-m", "add submodule\n\nReview: 1 round — test")
            res = self._run_gate(repo)
            self.assertEqual(res.returncode, 1)
            self.assertIn("submodules are forbidden", res.stderr)

    def test_missing_host_tool_returns_exit_2_prereq_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            manifest = {
                "schema": 1,
                "required": [
                    {"name": "git", "probe": ["--version"]},
                    {"name": "definitely_missing_binary_xyz_999", "probe": ["--version"]},
                ],
                "optional": [],
            }
            create_synthetic_repo(repo, manifest=manifest)
            res = self._run_gate(repo)
            self.assertEqual(res.returncode, 2)
            self.assertIn("HOST_PREREQ_ERROR", res.stderr)

    def test_never_writes_pass_on_failure_and_catches_silent_zero_exit_runner(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            create_synthetic_repo(
                repo,
                test_body="# Spec: REQ-SYN-001\nimport unittest\nclass F(unittest.TestCase):\n    def test_fail(self):\n        self.fail('boom')\n",
            )
            tree = _git(repo, "rev-parse", "HEAD^{tree}").stdout.strip()
            r_fail = self._run_gate(repo)
            self.assertEqual(r_fail.returncode, 1)
            self.assertFalse((repo / ".git/tze-cache/gate-pass" / tree).exists())

            # Replace run-tests with a broken silent-exit-0 script (no RUN_TESTS_SUMMARY).
            (repo / "tools/run-tests").write_text("#!/usr/bin/env python3\nimport sys\nsys.exit(0)\n", encoding="utf-8")
            (repo / "tools/run-tests").chmod(0o755)
            _git(repo, "add", "tools/run-tests")
            _git(repo, "commit", "-q", "-m", "silent runner\n\nReview: 1 round — test")
            tree2 = _git(repo, "rev-parse", "HEAD^{tree}").stdout.strip()
            r_silent = self._run_gate(repo)
            self.assertEqual(r_silent.returncode, 1)
            self.assertIn("expected exactly 1 RUN_TESTS_SUMMARY", r_silent.stderr)
            self.assertFalse((repo / ".git/tze-cache/gate-pass" / tree2).exists())


if __name__ == "__main__":
    unittest.main()
