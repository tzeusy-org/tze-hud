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


if __name__ == "__main__":
    unittest.main()
