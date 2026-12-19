"""Synthetic git-repo tests for tools/watch-main independent post-landing verification."""
# Spec: REQ-WATCH-001

from __future__ import annotations

import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_gate import _git, create_synthetic_repo  # noqa: E402


REPO_ROOT = Path(__file__).resolve().parents[2]
WATCH_MAIN = REPO_ROOT / "tools/watch-main"


class WatchMainTests(unittest.TestCase):
    def _run_watch(self, remote: Path, state_dir: Path, *extra: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                str(WATCH_MAIN),
                "--remote",
                str(remote),
                "--state-dir",
                str(state_dir),
                *extra,
            ],
            env=dict(os.environ),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )

    def test_pass_up_to_date_regression_history_rewrite_and_prereq_exit_2(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bare = tmp / "origin.git"
            bare.mkdir()
            _git(bare, "init", "--bare", "-q", "-b", "main")

            work = tmp / "work"
            create_synthetic_repo(work)
            _git(work, "remote", "add", "origin", str(bare))
            _git(work, "push", "-q", "origin", "main")
            good_head = _git(work, "rev-parse", "HEAD").stdout.strip()

            state_dir = tmp / "watch-state"

            # 1. Host prerequisite failure (impossible free disk requirement) -> exit 2, no report!
            r_prereq = self._run_watch(bare, state_dir, "--min-free-mb", "999999999")
            self.assertEqual(r_prereq.returncode, 2)
            self.assertIn("HOST_PREREQ_ERROR", r_prereq.stderr)
            self.assertFalse((state_dir / "runs").exists())

            # 2. Initial cold verification passes (exit 0) and advances last-seen.
            r1 = self._run_watch(bare, state_dir, "--min-free-mb", "1")
            self.assertEqual(r1.returncode, 0, r1.stdout + r1.stderr)
            self.assertIn("PASS verified", r1.stdout)

            # 3. Second run on same head exits 0 ("up to date").
            r2 = self._run_watch(bare, state_dir, "--min-free-mb", "1")
            self.assertEqual(r2.returncode, 0)
            self.assertIn("up to date", r2.stdout)

            # 4. Push a failing commit to origin/main -> exit 1 + immutable report.json!
            (work / "tests/test_smoke.py").write_text(
                "# Spec: REQ-SYN-001\nimport unittest\nclass Bad(unittest.TestCase):\n    def test_bad(self):\n        self.fail('regressed')\n",
                encoding="utf-8",
            )
            _git(work, "add", "tests/test_smoke.py")
            _git(work, "commit", "-q", "-m", "bad commit\n\nReview: 1 round — test")
            _git(work, "push", "-q", "origin", "main")

            r_bad = self._run_watch(bare, state_dir, "--min-free-mb", "1")
            self.assertEqual(r_bad.returncode, 1)
            self.assertIn("REGRESSION", r_bad.stderr)
            reports = list((state_dir / "runs").rglob("report.json"))
            self.assertEqual(len(reports), 1)
            data = json.loads(reports[0].read_text(encoding="utf-8"))
            self.assertEqual(data["kind"], "gate_failure")
            # Immutable read-only check (no write bits)
            mode = reports[0].stat().st_mode
            self.assertEqual(mode & (stat.S_IWUSR | stat.S_IWGRP | stat.S_IWOTH), 0)

            # 5. Force-push rewritten history -> exit 1 with kind=history_rewrite!
            _git(work, "reset", "--hard", good_head)
            _git(work, "commit", "--amend", "-q", "-m", "rewritten root\n\nReview: 1 round — rewrite")
            _git(work, "push", "--force", "-q", "origin", "main")

            r_rw = self._run_watch(bare, state_dir, "--min-free-mb", "1")
            self.assertEqual(r_rw.returncode, 1)
            self.assertIn("history rewrite", r_rw.stderr)
            all_reports = sorted((state_dir / "runs").rglob("report.json"))
            self.assertEqual(len(all_reports), 2)
            kinds = {json.loads(p.read_text(encoding="utf-8"))["kind"] for p in all_reports}
            self.assertIn("history_rewrite", kinds)

            # 6. No-op gate exiting 0 without writing gate-pass is caught as exit 1 regression!
            state_dir2 = tmp / "watch-noop"
            bare2 = tmp / "origin2.git"
            bare2.mkdir()
            _git(bare2, "init", "--bare", "-q", "-b", "main")
            w2 = tmp / "w2"
            create_synthetic_repo(w2)
            (w2 / "tools/gate").write_text("#!/usr/bin/env python3\nimport sys\nsys.exit(0)\n", encoding="utf-8")
            (w2 / "tools/gate").chmod(0o755)
            _git(w2, "add", "tools/gate")
            _git(w2, "commit", "-q", "-m", "noop\n\nReview: 1 round — test")
            _git(w2, "remote", "add", "origin", str(bare2))
            _git(w2, "push", "-q", "origin", "main")
            r_noop = self._run_watch(bare2, state_dir2, "--min-free-mb", "1")
            self.assertEqual(r_noop.returncode, 1)
            self.assertIn("no-op/unverified gate", r_noop.stderr)


if __name__ == "__main__":
    unittest.main()
