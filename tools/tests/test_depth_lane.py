"""Unit tests for tools/depth-lane scheduled depth-lane runner."""

from __future__ import annotations

from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
DEPTH_LANE = REPO_ROOT / "tools/depth-lane"


def _load_depth_lane_module():
    loader = SourceFileLoader("tze_depth_lane_mod", str(DEPTH_LANE))
    spec = spec_from_loader(loader.name, loader)
    assert spec is not None
    mod = module_from_spec(spec)
    sys.modules[spec.name] = mod
    loader.exec_module(mod)
    return mod


class DepthLaneTests(unittest.TestCase):
    def _run(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(DEPTH_LANE), "--repo", str(REPO_ROOT), *args],
            env=dict(os.environ),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )

    def test_list_profiles_and_steps(self) -> None:
        res = self._run("--list")
        self.assertEqual(res.returncode, 0, res.stderr)
        for profile in ("quick", "fuzz", "perf", "gpu", "gestures", "benchmark", "mutation", "full"):
            self.assertIn(profile, res.stdout)
        for step in (
            "fuzz-scene",
            "perf-unit",
            "perf-compositor-replay",
            "perf-vertical-slice",
            "perf-integration",
            "gpu-compositor",
            "constrained-envelope",
        ):
            self.assertIn(step, res.stdout)

    def test_seed_rotation_and_dry_run_json_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            rep1 = tmp / "r1.json"
            rep2 = tmp / "r2.json"
            rep3 = tmp / "r3.json"
            rep_explicit = tmp / "r4.json"

            r1 = self._run("--profile", "quick", "--date", "2026-12-22", "--dry-run", "--json-report", str(rep1))
            r2 = self._run("--profile", "quick", "--date", "2026-12-22", "--dry-run", "--json-report", str(rep2))
            r3 = self._run("--profile", "perf", "--date", "2026-12-23", "--dry-run", "--json-report", str(rep3))
            r4 = self._run(
                "--profile",
                "full",
                "--seed",
                "0xCafeBeef",
                "--proptest-cases",
                "512",
                "--dry-run",
                "--json-report",
                str(rep_explicit),
            )
            for res in (r1, r2, r3, r4):
                self.assertEqual(res.returncode, 0, res.stderr)

            d1 = json.loads(rep1.read_text(encoding="utf-8"))
            d2 = json.loads(rep2.read_text(encoding="utf-8"))
            d3 = json.loads(rep3.read_text(encoding="utf-8"))
            d4 = json.loads(rep_explicit.read_text(encoding="utf-8"))

            self.assertEqual(d1["seed"], d2["seed"])
            self.assertNotEqual(d1["seed"], d3["seed"])
            self.assertEqual(d1["seed_source"], "daily:2026-12-22")
            self.assertEqual(d4["seed"], "00000000cafebeef")
            self.assertEqual(d4["seed_source"], "explicit")
            self.assertEqual(d4["proptest_cases"], 512)
            self.assertTrue(d4["dry_run"])

            # Fuzz steps disable .proptest-regressions writes and receive base-10 u64 PROPTEST_RNG_SEED.
            fuzz_step = next(s for s in d1["steps"] if s["name"] == "fuzz-scene")
            self.assertEqual(fuzz_step["env_overrides"]["PROPTEST_DISABLE_FAILURE_PERSISTENCE"], "1")
            self.assertNotIn("PROPTEST_FAILURE_PERSISTENCE", fuzz_step["env_overrides"])
            self.assertEqual(fuzz_step["env_overrides"]["TZE_HUD_DEPTH_SEED"], d1["seed"])
            self.assertEqual(fuzz_step["env_overrides"]["PROPTEST_RNG_SEED"], str(int(d1["seed"], 16)))
            self.assertEqual(d1["proptest_rng_seed"], str(int(d1["seed"], 16)))
            self.assertEqual(fuzz_step["env_overrides"]["PROPTEST_CASES"], "256")
            self.assertIn("--lib", fuzz_step["command"])
            self.assertIn("--tests", fuzz_step["command"])

            # Perf profile covers unit, compositor vector_and_replay, vertical_slice, and both integration suites.
            perf_names = {s["name"] for s in d3["steps"]}
            self.assertIn("perf-compositor-replay", perf_names)
            perf_step = next(s for s in d3["steps"] if s["name"] == "perf-vertical-slice")
            self.assertEqual(perf_step["env_overrides"]["TZE_HUD_PERF_ASSERT"], "1")
            self.assertEqual(perf_step["env_overrides"]["PROPTEST_DISABLE_FAILURE_PERSISTENCE"], "1")
            self.assertEqual(perf_step["env_overrides"]["PROPTEST_RNG_SEED"], str(int(d3["seed"], 16)))
            perf_int = next(s for s in d3["steps"] if s["name"] == "perf-integration")
            self.assertIn("--", perf_int["command"])
            sep = perf_int["command"].index("--")
            self.assertEqual(
                perf_int["command"][sep + 1 :],
                ["text_stream_portal_cadence", "poc_acceptance"],
            )

            # Gestures step forwards --out under output_dir.
            gestures_step = next(s for s in d4["steps"] if s["name"] == "gestures-linux")
            self.assertTrue(gestures_step["command"][-1].endswith("/gestures"))

    def test_invalid_arguments_and_unwritable_report_exit_2(self) -> None:
        for bad_args in (
            ("--seed", "not-hex-zzz"),
            ("--date", "2026-99-99"),
            ("--timeout-secs", "0"),
            ("--proptest-cases", "0"),
            ("--step", "nonexistent-step"),
        ):
            res = self._run(*bad_args, "--dry-run")
            self.assertEqual(res.returncode, 2, f"expected exit 2 for {bad_args}, got {res.returncode}")

        # Unwritable --json-report target (existing directory) exits cleanly with code 2.
        with tempfile.TemporaryDirectory() as tmp_str:
            res = self._run("--profile", "quick", "--dry-run", "--json-report", tmp_str)
            self.assertEqual(res.returncode, 2)
            self.assertIn("failed to write --json-report", res.stderr)

    def test_execute_steps_pass_fail_fast_timeout_and_prereq(self) -> None:
        mod = _load_depth_lane_module()
        with tempfile.TemporaryDirectory() as tmp_str:
            cwd = Path(tmp_str)

            # 1. Passing step returns exit 0.
            ok_step = mod.DepthStep(
                name="ok",
                category="test",
                description="passes",
                command=[sys.executable, "-c", "print('ok')"],
                env_overrides={"TZE_HUD_DEPTH_SEED": "0000000000000001"},
                default_timeout_secs=10,
            )
            rc, recs = mod.execute_steps([ok_step], cwd=cwd, timeout_override=None, dry_run=False, fail_fast=False)
            self.assertEqual(rc, 0)
            self.assertEqual(recs[0]["status"], "passed")

            # 2. Failure + fail_fast skips subsequent step.
            fail_step = mod.DepthStep(
                name="boom",
                category="test",
                description="fails",
                command=[sys.executable, "-c", "import sys; sys.exit(1)"],
                env_overrides={},
                default_timeout_secs=10,
            )
            rc_fail, recs_fail = mod.execute_steps(
                [fail_step, ok_step], cwd=cwd, timeout_override=None, dry_run=False, fail_fast=True
            )
            self.assertEqual(rc_fail, 1)
            self.assertEqual(len(recs_fail), 1)
            self.assertEqual(recs_fail[0]["status"], "failed")

            # 3. Timeout kills process and classifies as exit 1 timeout.
            slow_step = mod.DepthStep(
                name="hang",
                category="test",
                description="times out",
                command=[sys.executable, "-c", "import time; time.sleep(30)"],
                env_overrides={},
                default_timeout_secs=1,
            )
            rc_to, recs_to = mod.execute_steps([slow_step], cwd=cwd, timeout_override=1, dry_run=False, fail_fast=False)
            self.assertEqual(rc_to, 1)
            self.assertEqual(recs_to[0]["status"], "timeout")
            self.assertEqual(recs_to[0]["exit_code"], 124)

            # 4. Missing host prerequisite returns exit 2 (never silent pass).
            prereq_step = mod.DepthStep(
                name="needs-tool",
                category="test",
                description="missing prereq",
                command=[sys.executable, "-c", "print('should not run')"],
                env_overrides={},
                default_timeout_secs=10,
                prereq_check=lambda: "missing required tool xyz",
            )
            rc_pre, recs_pre = mod.execute_steps(
                [prereq_step], cwd=cwd, timeout_override=None, dry_run=False, fail_fast=False
            )
            self.assertEqual(rc_pre, 2)
            self.assertEqual(recs_pre[0]["status"], "prereq_error")
            self.assertIn("missing required tool xyz", str(recs_pre[0]["detail"]))

            # 5. Subprocess exit 2 on a normal/mutation step (e.g., cargo-mutants surviving mutant)
            # is classified as failed (overall exit 1), NOT prereq_error!
            mutant_step = mod.DepthStep(
                name="mutation-check",
                category="mutation",
                description="missed mutant returns exit 2",
                command=[sys.executable, "-c", "import sys; sys.exit(2)"],
                env_overrides={},
                default_timeout_secs=10,
            )
            rc_mut, recs_mut = mod.execute_steps(
                [mutant_step], cwd=cwd, timeout_override=None, dry_run=False, fail_fast=False
            )
            self.assertEqual(rc_mut, 1)
            self.assertEqual(recs_mut[0]["status"], "failed")
            self.assertEqual(recs_mut[0]["exit_code"], 2)

            # 6. Subprocess exit 2 on a step declaring prereq_exit_code=2 classifies as prereq_error (exit 2).
            env_prereq_step = mod.DepthStep(
                name="constrained-envelope",
                category="benchmark",
                description="script exits 2 on missing host prereq",
                command=[sys.executable, "-c", "import sys; sys.exit(2)"],
                env_overrides={},
                default_timeout_secs=10,
                prereq_exit_code=2,
            )
            rc_ep, recs_ep = mod.execute_steps(
                [env_prereq_step], cwd=cwd, timeout_override=None, dry_run=False, fail_fast=False
            )
            self.assertEqual(rc_ep, 2)
            self.assertEqual(recs_ep[0]["status"], "prereq_error")

    def test_print_and_install_schedule_systemd_and_cron(self) -> None:
        # Print systemd schedule captures PATH/CARGO_HOME and formats valid unit + timer.
        res = self._run("--profile", "quick", "--print-schedule", "systemd")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("# --- tze-hud-depth-lane.service ---", res.stdout)
        self.assertIn("# --- tze-hud-depth-lane.timer ---", res.stdout)
        self.assertIn("OnCalendar=daily", res.stdout)
        self.assertIn("--profile quick", res.stdout)
        self.assertIn('Environment="PATH=', res.stdout)

        # Print cron schedule formats 5-field cron with env wrapper and escaped % if present.
        res_cron = self._run(
            "--profile",
            "perf",
            "--cron-schedule",
            "30 2 * * *",
            "--print-schedule",
            "cron",
        )
        self.assertEqual(res_cron.returncode, 0, res_cron.stderr)
        self.assertIn("30 2 * * * env ", res_cron.stdout)
        self.assertIn("--profile perf", res_cron.stdout)

        with tempfile.TemporaryDirectory() as tmp_str:
            sched_dir = Path(tmp_str) / "systemd-user"
            # Dry-run install does not create directory or write files.
            dry = self._run(
                "--profile",
                "quick",
                "--install-schedule",
                "systemd",
                "--schedule-dir",
                str(sched_dir),
            )
            self.assertEqual(dry.returncode, 0, dry.stderr)
            self.assertIn("DRY-RUN install-schedule", dry.stdout)
            self.assertFalse(sched_dir.exists())

            # --apply writes both unit and timer atomically with 0644 perms and prints activation hint.
            applied = self._run(
                "--profile",
                "quick",
                "--step",
                "fuzz-scene",
                "--proptest-cases",
                "512",
                "--timeout-secs",
                "420",
                "--output-dir",
                str(Path(tmp_str) / "out"),
                "--json-report",
                str(Path(tmp_str) / "rep.json"),
                "--fail-fast",
                "--install-schedule",
                "systemd",
                "--schedule-dir",
                str(sched_dir),
                "--unit-name",
                "custom-depth",
                "--on-calendar",
                "*-*-* 04:00:00",
                "--apply",
            )
            self.assertEqual(applied.returncode, 0, applied.stderr)
            svc = sched_dir / "custom-depth.service"
            tmr = sched_dir / "custom-depth.timer"
            self.assertTrue(svc.is_file())
            self.assertTrue(tmr.is_file())
            self.assertEqual(svc.stat().st_mode & 0o777, 0o644)
            self.assertEqual(tmr.stat().st_mode & 0o777, 0o644)
            svc_text = svc.read_text(encoding="utf-8")
            for expected_flag in (
                "--step fuzz-scene",
                "--proptest-cases 512",
                "--timeout-secs 420",
                "--output-dir",
                "--json-report",
                "--fail-fast",
            ):
                self.assertIn(expected_flag, svc_text)
            self.assertIn("OnCalendar=*-*-* 04:00:00", tmr.read_text(encoding="utf-8"))
            self.assertIn("Unit=custom-depth.service", tmr.read_text(encoding="utf-8"))
            self.assertIn("systemctl --user enable --now custom-depth.timer", applied.stdout)

            # Cron install with --schedule-dir --apply writes 0644 cron file and does not touch crontab.
            cron_dir = Path(tmp_str) / "cron-out"
            applied_cron = self._run(
                "--profile",
                "quick",
                "--install-schedule",
                "cron",
                "--schedule-dir",
                str(cron_dir),
                "--unit-name",
                "custom-depth",
                "--cron-schedule",
                "15 3 * * 1-5",
                "--apply",
            )
            self.assertEqual(applied_cron.returncode, 0, applied_cron.stderr)
            cron_file = cron_dir / "custom-depth.cron"
            self.assertTrue(cron_file.is_file())
            self.assertEqual(cron_file.stat().st_mode & 0o777, 0o644)
            self.assertIn("15 3 * * 1-5 env ", cron_file.read_text(encoding="utf-8"))

            # Direct render_schedule_files escaping: %, $, ", \, spaces, single-pass @EXEC_START@, env validation.
            mod = _load_depth_lane_module()
            tricky_path = Path(tmp_str) / 'dir %h $X "q" @EXEC_START@'
            sd = mod.render_schedule_files(
                "systemd",
                unit_name="esc-test",
                on_calendar="daily",
                cron_schedule="15 3 * * *",
                python_exe="/usr/bin/python3",
                depth_script=tricky_path / "depth-lane",
                repo_root=tricky_path,
                profile="quick",
                steps=[],
                proptest_cases=None,
                timeout_secs=None,
                output_dir=None,
                json_report=None,
                fail_fast=False,
                env_vars=[("PATH", '/usr/bin:%p:"q"\\tail')],
            )
            self.assertIn("%%h", sd["esc-test.service"])
            self.assertIn("$$X", sd["esc-test.service"])
            self.assertIn('\\"q\\"', sd["esc-test.service"])
            self.assertIn("%%p", sd["esc-test.service"])
            self.assertEqual(sd["esc-test.service"].count("ExecStart="), 1)
            cr = mod.render_schedule_files(
                "cron",
                unit_name="esc-test",
                on_calendar="daily",
                cron_schedule="15 3 * * *",
                python_exe="/usr/bin/python3",
                depth_script=tricky_path / "depth-lane",
                repo_root=tricky_path,
                profile="quick",
                steps=[],
                proptest_cases=None,
                timeout_secs=None,
                output_dir=None,
                json_report=None,
                fail_fast=False,
                env_vars=[("PATH", "/usr/bin:%p")],
            )
            self.assertIn(r"\%h", cr["esc-test.cron"])
            self.assertIn(r"\%p", cr["esc-test.cron"])
            with self.assertRaises(ValueError):
                mod.render_schedule_files(
                    "systemd",
                    unit_name="bad-env",
                    on_calendar="daily",
                    cron_schedule="15 3 * * *",
                    python_exe="/usr/bin/python3",
                    depth_script=DEPTH_LANE,
                    repo_root=REPO_ROOT,
                    profile="quick",
                    steps=[],
                    proptest_cases=None,
                    timeout_secs=None,
                    output_dir=None,
                    json_report=None,
                    fail_fast=False,
                    env_vars=[("PATH", "/usr/bin\nExecStart=/bin/sh")],
                )

            # Cron install without --schedule-dir fails with exit 2 (never edits live crontab).
            bad_cron = self._run("--install-schedule", "cron")
            self.assertEqual(bad_cron.returncode, 2)
            self.assertIn("--schedule-dir", bad_cron.stderr)

            # Reject frozen --seed/--date, conflicting --dry-run/--list, invalid unit name,
            # invalid/injected cron expr, backslash/control chars in on-calendar, and unknown steps.
            for bad_args in (
                ("--seed", "deadbeef", "--print-schedule", "systemd"),
                ("--date", "2026-12-23", "--print-schedule", "systemd"),
                ("--dry-run", "--install-schedule", "systemd", "--apply", "--schedule-dir", str(sched_dir)),
                ("--list", "--print-schedule", "systemd"),
                ("--unit-name", "../bad", "--print-schedule", "systemd"),
                ("--cron-schedule", "* * *", "--print-schedule", "cron"),
                ("--cron-schedule", "15 3 * * *%evil", "--print-schedule", "cron"),
                ("--cron-schedule", "not a valid cron expr", "--print-schedule", "cron"),
                ("--on-calendar", "daily\\", "--print-schedule", "systemd"),
                ("--on-calendar", "daily\nExecStart=/bin/sh", "--print-schedule", "systemd"),
                ("--step", "not-a-step", "--print-schedule", "systemd"),
            ):
                bad = self._run(*bad_args)
                self.assertEqual(bad.returncode, 2, f"expected exit 2 for {bad_args}, got {bad.returncode}")


if __name__ == "__main__":
    unittest.main()
