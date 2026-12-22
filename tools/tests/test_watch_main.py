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
    def _run_watch(
        self,
        remote: Path,
        state_dir: Path,
        *extra: str,
        env_override: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        if env_override:
            env.update(env_override)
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
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )

    def _run_raw(
        self,
        *args: str,
        env_overrides: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = dict(os.environ)
        if env_overrides:
            env.update(env_overrides)
        return subprocess.run(
            [sys.executable, str(WATCH_MAIN), *args],
            env=env,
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

    def test_beads_repo_targets_bd_with_dash_c_and_deduplicates(self) -> None:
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

            beads_repo = tmp / "tracker-repo"
            beads_repo.mkdir()
            state_dir = tmp / "watch-state"

            # Fake `bd` executable that logs its invocation argv + cwd.
            fake_bin = tmp / "fake-bin"
            fake_bin.mkdir()
            bd_log = tmp / "bd-calls.jsonl"
            fake_bd = fake_bin / "bd"
            fake_bd.write_text(
                f"#!{sys.executable}\n"
                "import json, os, sys\n"
                f"with open({str(bd_log)!r}, 'a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps({'argv': sys.argv[1:], 'cwd': os.getcwd()}) + '\\n')\n"
                "print('created hud-fake1')\n",
                encoding="utf-8",
            )
            fake_bd.chmod(0o755)
            fake_env = {"PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}

            # Nonexistent --beads-repo fails closed as host prerequisite error (exit 2).
            r_missing = self._run_watch(
                bare,
                state_dir,
                "--min-free-mb",
                "1",
                "--file-bead",
                "--beads-repo",
                str(tmp / "does-not-exist"),
                env_override=fake_env,
            )
            self.assertEqual(r_missing.returncode, 2)
            self.assertIn("HOST_PREREQ_ERROR", r_missing.stderr)
            self.assertFalse(bd_log.exists())

            # Pass baseline first.
            r_ok = self._run_watch(
                bare,
                state_dir,
                "--min-free-mb",
                "1",
                "--file-bead",
                "--beads-repo",
                str(beads_repo),
                env_override=fake_env,
            )
            self.assertEqual(r_ok.returncode, 0, r_ok.stdout + r_ok.stderr)
            self.assertFalse(bd_log.exists())

            # Push a failing commit -> files one bead via `bd -C <beads_repo> create ...`.
            (work / "tests/test_smoke.py").write_text(
                "# Spec: REQ-SYN-001\nimport unittest\nclass Bad(unittest.TestCase):\n    def test_bad(self):\n        self.fail('regressed')\n",
                encoding="utf-8",
            )
            _git(work, "add", "tests/test_smoke.py")
            _git(work, "commit", "-q", "-m", "bad commit\n\nReview: 1 round — test")
            _git(work, "push", "-q", "origin", "main")

            r_bad1 = self._run_watch(
                bare,
                state_dir,
                "--min-free-mb",
                "1",
                "--file-bead",
                "--beads-repo",
                str(beads_repo),
                env_override=fake_env,
            )
            self.assertEqual(r_bad1.returncode, 1)
            # Re-running against the same red commit does not file a duplicate bead.
            r_bad2 = self._run_watch(
                bare,
                state_dir,
                "--min-free-mb",
                "1",
                "--file-bead",
                "--beads-repo",
                str(beads_repo),
                env_override=fake_env,
            )
            self.assertEqual(r_bad2.returncode, 1)

            # Force-push rewritten history also files a bead targeting --beads-repo.
            _git(work, "reset", "--hard", good_head)
            _git(work, "commit", "--amend", "-q", "-m", "rewritten\n\nReview: 1 round — rewrite")
            _git(work, "push", "--force", "-q", "origin", "main")
            r_rw = self._run_watch(
                bare,
                state_dir,
                "--min-free-mb",
                "1",
                "--file-bead",
                "--beads-repo",
                str(beads_repo),
                env_override=fake_env,
            )
            self.assertEqual(r_rw.returncode, 1)

            calls = [json.loads(line) for line in bd_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(calls), 2)
            for call in calls:
                self.assertEqual(call["argv"][:3], ["-C", str(beads_repo.resolve()), "create"])
                self.assertEqual(call["cwd"], str(beads_repo.resolve()))
            self.assertTrue(any("gate_failure" in " ".join(c["argv"]) for c in calls))
            self.assertTrue(any("history_rewrite" in " ".join(c["argv"]) for c in calls))

    def test_schedule_print_dry_run_and_apply_install(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            sched_dir = tmp / "systemd-user"
            cron_dir = tmp / "cron-out"
            beads_repo = tmp / "my beads%repo"

            # Print systemd and cron templates without mutating disk (verifies % and $ escaping).
            p_sys = self._run_raw(
                "--print-schedule",
                "systemd",
                "--branch",
                "release%1",
                "--remote",
                "https://example.invalid/$REPO/repo.git",
                "--state-dir",
                str(tmp / "state $dir"),
                "--beads-repo",
                str(beads_repo),
                "--file-bead",
                "--interval-minutes",
                "10",
            )
            self.assertEqual(p_sys.returncode, 0, p_sys.stderr)
            self.assertIn("OnUnitActiveSec=10min", p_sys.stdout)
            self.assertIn("(release%%1)", p_sys.stdout)
            self.assertIn("https://example.invalid/$$REPO/repo.git", p_sys.stdout)
            self.assertIn("state $$dir", p_sys.stdout)
            self.assertIn("--beads-repo", p_sys.stdout)
            self.assertIn("my beads%%repo", p_sys.stdout)
            self.assertIn("--file-bead", p_sys.stdout)
            self.assertIn('Environment="PATH=', p_sys.stdout)
            self.assertIn('Environment="TZE_OFFLINE_PYTHON=', p_sys.stdout)

            p_cron = self._run_raw(
                "--print-schedule",
                "cron",
                "--remote",
                "https://example.invalid/repo.git",
                "--state-dir",
                str(tmp / "state"),
                "--beads-repo",
                str(beads_repo),
                "--interval-minutes",
                "15",
            )
            self.assertEqual(p_cron.returncode, 0, p_cron.stderr)
            self.assertIn("*/15 * * * *", p_cron.stdout)
            self.assertRegex(p_cron.stdout, r"env (?:'PATH=|PATH=)")
            self.assertIn("TZE_OFFLINE_PYTHON=", p_cron.stdout)
            self.assertIn(r"my beads\%repo", p_cron.stdout)

            # --install-schedule is dry-run by default (creates zero files).
            dry = self._run_raw(
                "--install-schedule",
                "systemd",
                "--schedule-dir",
                str(sched_dir),
                "--remote",
                "https://example.invalid/repo.git",
                "--state-dir",
                str(tmp / "state"),
            )
            self.assertEqual(dry.returncode, 0, dry.stderr)
            self.assertIn("DRY-RUN", dry.stdout)
            self.assertFalse(sched_dir.exists())

            # --apply writes atomic unit + timer into --schedule-dir.
            applied = self._run_raw(
                "--install-schedule",
                "systemd",
                "--schedule-dir",
                str(sched_dir),
                "--remote",
                "https://example.invalid/repo.git",
                "--state-dir",
                str(tmp / "state"),
                "--unit-name",
                "custom-watch",
                "--apply",
            )
            self.assertEqual(applied.returncode, 0, applied.stderr)
            self.assertTrue((sched_dir / "custom-watch.service").is_file())
            self.assertTrue((sched_dir / "custom-watch.timer").is_file())
            self.assertIn("Unit=custom-watch.service", (sched_dir / "custom-watch.timer").read_text(encoding="utf-8"))

            # Cron install writes .cron file only under explicit --schedule-dir with --apply.
            applied_cron = self._run_raw(
                "--install-schedule",
                "cron",
                "--schedule-dir",
                str(cron_dir),
                "--remote",
                "https://example.invalid/repo.git",
                "--state-dir",
                str(tmp / "state"),
                "--interval-minutes",
                "60",
                "--apply",
            )
            self.assertEqual(applied_cron.returncode, 0, applied_cron.stderr)
            cron_file = cron_dir / "tze-hud-watch-main.cron"
            self.assertTrue(cron_file.is_file())
            self.assertIn("0 * * * *", cron_file.read_text(encoding="utf-8"))

            # Invalid cron interval, path-traversal unit name, and newline/control-char injections are rejected.
            bad_cron = self._run_raw("--print-schedule", "cron", "--interval-minutes", "25")
            self.assertEqual(bad_cron.returncode, 2)
            bad_unit = self._run_raw("--print-schedule", "systemd", "--unit-name", "../evil")
            self.assertEqual(bad_unit.returncode, 2)
            missing_args = self._run_raw("--install-schedule", "systemd", "--schedule-dir", str(sched_dir), "--apply")
            self.assertEqual(missing_args.returncode, 2)
            for flag, bad_val in (
                ("--branch", "main\nExecStart=/bin/evil"),
                ("--remote", "https://example.invalid/repo.git\r\nExecStart=/bin/evil"),
                ("--state-dir", str(tmp / "bad\nstate")),
                ("--beads-repo", str(tmp / "bad\rbeads")),
            ):
                bad_ctrl = self._run_raw("--print-schedule", "systemd", flag, bad_val)
                self.assertEqual(bad_ctrl.returncode, 2, f"expected exit 2 for {flag} control char")

            # Special characters in captured env vars are escaped cleanly (systemd %% / \\ / \" and literal $;
            # cron shlex quoting + \%), relative paths are absolutized, RUSTUP_HOME is preserved, and
            # control-character injection in env vars fails closed with exit 2 on both systemd and cron.
            env_special = {
                "TZE_OFFLINE_PYTHON": r'/opt/py%1/$venv/a "b"\python3',
                "TZE_OFFLINE_CARGO_HOME": "relative/cargo%2/@EXEC_START@",
                "RUSTUP_HOME": "/opt/rustup dir",
            }
            p_env = self._run_raw(
                "--print-schedule",
                "systemd",
                "--remote",
                "https://example.invalid/repo.git",
                "--state-dir",
                str(tmp / "state"),
                env_overrides=env_special,
            )
            self.assertEqual(p_env.returncode, 0, p_env.stderr)
            self.assertIn(r'Environment="TZE_OFFLINE_PYTHON=/opt/py%%1/$venv/a \"b\"\\python3"', p_env.stdout)
            expected_abs_cargo = os.path.abspath("relative/cargo%2/@EXEC_START@").replace("%", "%%")
            self.assertIn(f'Environment="TZE_OFFLINE_CARGO_HOME={expected_abs_cargo}"', p_env.stdout)
            self.assertIn('Environment="RUSTUP_HOME=/opt/rustup dir"', p_env.stdout)

            p_cron_env = self._run_raw(
                "--print-schedule",
                "cron",
                "--remote",
                "https://example.invalid/repo.git",
                "--state-dir",
                str(tmp / "state"),
                env_overrides=env_special,
            )
            self.assertEqual(p_cron_env.returncode, 0, p_cron_env.stderr)
            self.assertIn(r"TZE_OFFLINE_PYTHON=/opt/py\%1/$venv/", p_cron_env.stdout)
            self.assertIn("RUSTUP_HOME=/opt/rustup dir", p_cron_env.stdout)

            for kind in ("systemd", "cron"):
                p_bad_env = self._run_raw(
                    "--print-schedule",
                    kind,
                    env_overrides={"TZE_OFFLINE_PYTHON": "/opt/py\nExecStart=/bin/evil"},
                )
                self.assertEqual(p_bad_env.returncode, 2, f"expected exit 2 for {kind} newline env")


if __name__ == "__main__":
    unittest.main()
