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
        for profile in ("quick", "advisories", "fuzz", "perf", "gpu", "gestures", "benchmark", "mutation", "full"):
            self.assertIn(profile, res.stdout)
        for step in (
            "cargo-deny-advisories",
            "fuzz-scene",
            "perf-unit",
            "perf-compositor-replay",
            "perf-vertical-slice",
            "perf-integration",
            "gpu-compositor",
            "constrained-envelope",
        ):
            self.assertIn(step, res.stdout)

        mod = _load_depth_lane_module()
        self.assertEqual(mod.PROFILES["advisories"], ("cargo-deny-advisories",))
        self.assertNotIn("cargo-deny-advisories", mod.PROFILES["quick"])
        self.assertNotIn("cargo-deny-advisories", mod.PROFILES["full"])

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
                ("--beads-repo", "/tmp/bad\nExecStart=/bin/sh", "--print-schedule", "systemd"),
                ("--step", "not-a-step", "--print-schedule", "systemd"),
            ):
                bad = self._run(*bad_args)
                self.assertEqual(bad.returncode, 2, f"expected exit 2 for {bad_args}, got {bad.returncode}")

            # Schedule rendering forwards --file-bead and --beads-repo for advisories profile (systemd + cron).
            adv_sched = self._run(
                "--profile",
                "advisories",
                "--unit-name",
                "tze-hud-advisories",
                "--file-bead",
                "--beads-repo",
                str(REPO_ROOT),
                "--print-schedule",
                "systemd",
            )
            self.assertEqual(adv_sched.returncode, 0, adv_sched.stderr)
            self.assertIn("--profile advisories", adv_sched.stdout)
            self.assertIn("--file-bead", adv_sched.stdout)
            self.assertIn(f"--beads-repo {REPO_ROOT}", adv_sched.stdout)
            self.assertIn("After=network-online.target", adv_sched.stdout)
            self.assertIn("Wants=network-online.target", adv_sched.stdout)

            adv_cron = self._run(
                "--profile",
                "advisories",
                "--file-bead",
                "--beads-repo",
                str(REPO_ROOT),
                "--print-schedule",
                "cron",
            )
            self.assertEqual(adv_cron.returncode, 0, adv_cron.stderr)
            self.assertIn("--profile advisories", adv_cron.stdout)
            self.assertIn("--file-bead", adv_cron.stdout)
            self.assertIn(f"--beads-repo {REPO_ROOT}", adv_cron.stdout)

    def test_classify_cargo_deny_advisories_all_outcomes(self) -> None:
        mod = _load_depth_lane_module()

        # 1. Clean pass with waived advisory note + yanked warning -> passed, zero advisory IDs.
        pass_out = "\n".join(
            [
                json.dumps(
                    {
                        "type": "diagnostic",
                        "fields": {
                            "severity": "note",
                            "message": "advisory RUSTSEC-2023-0071 is ignored in deny.toml",
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "diagnostic",
                        "fields": {"severity": "warning", "code": "A006", "message": "detected yanked crate"},
                    }
                ),
                json.dumps(
                    {
                        "type": "summary",
                        "fields": {"advisories": {"errors": 0, "warnings": 1, "helps": 0, "notes": 16}},
                    }
                ),
            ]
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(0, pass_out, "")
        self.assertEqual(status, "passed")
        self.assertEqual(ids, [])
        self.assertIn("0 unwaived", detail)

        # 2. Unwaived advisory failure extracts only authoritative advisory.id (ignores waived notes & prose).
        fail_out = "\n".join(
            [
                json.dumps(
                    {
                        "type": "diagnostic",
                        "fields": {"severity": "note", "message": "ignored RUSTSEC-2023-0071"},
                    }
                ),
                json.dumps(
                    {
                        "type": "diagnostic",
                        "fields": {
                            "severity": "error",
                            "code": "A001",
                            "message": "Vulnerability in demo crate (see related RUSTSEC-2019-0001)",
                            "advisory": {
                                "id": "RUSTSEC-2026-9999",
                                "package": "demo",
                                "description": "supersedes RUSTSEC-2018-0002",
                            },
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "summary",
                        "fields": {"advisories": {"errors": 1, "warnings": 0, "helps": 0, "notes": 1}},
                    }
                ),
            ]
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(1, fail_out, "")
        self.assertEqual(status, "failed")
        self.assertEqual(ids, ["RUSTSEC-2026-9999"])
        self.assertIn("RUSTSEC-2026-9999", detail)
        self.assertNotIn("RUSTSEC-2023-0071", detail)
        self.assertNotIn("RUSTSEC-2019-0001", detail)
        self.assertNotIn("RUSTSEC-2018-0002", detail)

        # 3. Config error diagnostic quoting a waived RUSTSEC ID must NOT extract advisory_ids (no dedup poisoning).
        cfg_diag = json.dumps(
            {
                "type": "diagnostic",
                "fields": {
                    "severity": "error",
                    "code": "unexpected-keys",
                    "message": "unexpected key near RUSTSEC-2023-0071 in deny.toml",
                },
            }
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(1, "", cfg_diag)
        self.assertEqual(status, "failed")
        self.assertEqual(ids, [])
        self.assertIn("unexpected-keys", detail)

        # 4. Network / advisory-DB fetch failure with no summary -> prereq_error (exit 2).
        net_err = json.dumps(
            {
                "type": "log",
                "fields": {
                    "level": "ERROR",
                    "message": "failed to fetch crates: Could not connect to server (offline)",
                },
            }
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(1, "", net_err)
        self.assertEqual(status, "prereq_error")
        self.assertEqual(ids, [])
        self.assertIn("Could not connect", detail)

        # 5. Non-network cargo metadata failure ("failed to fetch crates: error: failed to parse manifest") -> failed (exit 1).
        manifest_err = json.dumps(
            {
                "type": "log",
                "fields": {
                    "level": "ERROR",
                    "message": "failed to fetch crates: error: failed to parse manifest at `/repo/Cargo.toml`",
                },
            }
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(1, "", manifest_err)
        self.assertEqual(status, "failed")
        self.assertEqual(ids, [])
        self.assertIn("failed to parse manifest", detail)

        # 6. JSON WARN log + plain-text stderr network error -> prereq_error returning matching plain line.
        warn_plus_plain_net = "\n".join(
            [
                json.dumps({"type": "log", "fields": {"level": "WARN", "message": "advisory cache stale"}}),
                "fatal: unable to access 'https://github.com/RustSec/advisory-db': Could not resolve host",
            ]
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(1, "", warn_plus_plain_net)
        self.assertEqual(status, "prereq_error")
        self.assertEqual(ids, [])
        self.assertIn("Could not resolve host", detail)

        # 7. JSON WARN containing network marker + fatal non-network ERROR -> failed (WARN cannot override ERROR).
        warn_plus_cfg_err = "\n".join(
            [
                json.dumps({"type": "log", "fields": {"level": "WARN", "message": "mirror check timed out"}}),
                json.dumps(
                    {
                        "type": "log",
                        "fields": {"level": "ERROR", "message": "failed to deserialize deny.toml: unknown field"},
                    }
                ),
            ]
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(1, "", warn_plus_cfg_err)
        self.assertEqual(status, "failed")
        self.assertEqual(ids, [])
        self.assertIn("deserialize", detail)

        # 8. Exit 0 without a clean advisories summary, or bool errors -> fail-closed failed (exit 1).
        status, detail, ids = mod._classify_cargo_deny_advisories(0, "", "")
        self.assertEqual(status, "failed")
        self.assertEqual(ids, [])
        self.assertIn("fail-closed", detail)

        bool_summary = json.dumps(
            {"type": "summary", "fields": {"advisories": {"errors": False, "warnings": 0, "helps": 0, "notes": 0}}}
        )
        status, detail, ids = mod._classify_cargo_deny_advisories(0, bool_summary, "")
        self.assertEqual(status, "failed")
        self.assertIn("fail-closed", detail)

    def test_advisories_persistent_artifacts_and_deduped_bead_filing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bin_dir = tmp / "bin"
            bin_dir.mkdir()
            bd_log = tmp / "bd-calls.jsonl"
            fake_beads_repo = tmp / "beads-repo"
            fake_beads_repo.mkdir()
            out_root = tmp / "runs"

            fake_cargo = bin_dir / "cargo"
            fake_cargo.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "args = sys.argv[1:]\n"
                "if args == ['deny', '--version']:\n"
                "    print('cargo-deny 0.20.2')\n"
                "    raise SystemExit(0)\n"
                "assert '--locked' in args, f'expected --locked in {args}'\n"
                "mode = os.environ.get('FAKE_DENY_MODE', 'pass')\n"
                "if mode == 'pass':\n"
                "    print(json.dumps({'type': 'summary', 'fields': {'advisories': {'errors': 0, 'warnings': 0, 'helps': 0, 'notes': 0}}}))\n"
                "    raise SystemExit(0)\n"
                "if mode == 'network':\n"
                "    print(json.dumps({'type': 'log', 'fields': {'level': 'ERROR', 'message': 'unable to update advisory db: could not resolve host'}}), file=sys.stderr)\n"
                "    raise SystemExit(1)\n"
                "if mode == 'unexpected':\n"
                "    print(json.dumps({'type': 'log', 'fields': {'level': 'ERROR', 'message': 'invalid deny.toml syntax'}}), file=sys.stderr)\n"
                "    raise SystemExit(1)\n"
                "adv_id = os.environ.get('FAKE_ADV_ID', 'RUSTSEC-2026-9999')\n"
                "print(json.dumps({'type': 'diagnostic', 'fields': {'severity': 'error', 'code': 'A001', 'message': 'vuln in pkg', 'advisory': {'id': adv_id}}}))\n"
                "print(json.dumps({'type': 'summary', 'fields': {'advisories': {'errors': 1, 'warnings': 0, 'helps': 0, 'notes': 0}}}))\n"
                "raise SystemExit(1)\n",
                encoding="utf-8",
            )
            fake_cargo.chmod(0o755)

            fake_bd = bin_dir / "bd"
            fake_bd.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "with open(os.environ['FAKE_BD_LOG'], 'a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps({'argv': sys.argv[1:], 'cwd': os.getcwd()}) + '\\n')\n"
                "if os.environ.get('FAKE_BD_FAIL') == '1':\n"
                "    print('transient dolt error', file=sys.stderr)\n"
                "    raise SystemExit(1)\n"
                "print('Created issue: hud-fake1')\n",
                encoding="utf-8",
            )
            fake_bd.chmod(0o755)

            base_env = dict(os.environ)
            base_env["HOME"] = str(tmp / "home")
            base_env["PATH"] = f"{bin_dir}{os.pathsep}{base_env.get('PATH', '')}"
            base_env["FAKE_BD_LOG"] = str(bd_log)

            def run_adv(
                run_name: str,
                mode: str,
                *,
                adv_id: str = "RUSTSEC-2026-9999",
                bd_fail: bool = False,
                extra: tuple[str, ...] = (),
            ):
                env = dict(
                    base_env,
                    FAKE_DENY_MODE=mode,
                    FAKE_ADV_ID=adv_id,
                    FAKE_BD_FAIL="1" if bd_fail else "0",
                )
                return subprocess.run(
                    [
                        sys.executable,
                        str(DEPTH_LANE),
                        "--repo",
                        str(REPO_ROOT),
                        "--profile",
                        "advisories",
                        "--output-dir",
                        str(out_root / run_name),
                        "--file-bead",
                        "--beads-repo",
                        str(fake_beads_repo),
                        *extra,
                    ],
                    env=env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    close_fds=True,
                )

            # 0. --dry-run --file-bead writes nothing and never invokes bd.
            res_dry = run_adv("r-dry", "fail", extra=("--dry-run",))
            self.assertEqual(res_dry.returncode, 0, res_dry.stderr)
            self.assertFalse((out_root / "r-dry").exists())
            self.assertFalse(bd_log.exists())

            # 1. Pass writes persistent report.json (0444) and step log (0644) without --json-report, and files 0 beads.
            res_pass = run_adv("r-pass", "pass")
            self.assertEqual(res_pass.returncode, 0, res_pass.stderr)
            self.assertIn("report=", res_pass.stdout)
            pass_rep = out_root / "r-pass" / "report.json"
            pass_log = out_root / "r-pass" / "cargo-deny-advisories.log"
            self.assertTrue(pass_rep.is_file())
            self.assertTrue(pass_log.is_file())
            self.assertEqual(pass_rep.stat().st_mode & 0o777, 0o444)
            self.assertEqual(pass_log.stat().st_mode & 0o777, 0o644)
            self.assertFalse(bd_log.exists())
            # Dedup state must NOT be created in output_dir.parent (/tmp hazard).
            self.assertFalse((out_root / ".reported").exists())

            # 2. Network/DB fetch failure exits 2 (prereq_error) and NEVER files a vulnerability bead.
            res_net = run_adv("r-net", "network")
            self.assertEqual(res_net.returncode, 2, res_net.stderr)
            self.assertFalse(bd_log.exists())
            net_data = json.loads((out_root / "r-net" / "report.json").read_text(encoding="utf-8"))
            self.assertEqual(net_data["steps"][0]["status"], "prereq_error")

            # 3a. Transient `bd` failure warns cleanly and does NOT record dedup marker so next run retries.
            res_bd_err = run_adv("r-bd-err", "fail", adv_id="RUSTSEC-2026-9999", bd_fail=True)
            self.assertEqual(res_bd_err.returncode, 1)
            self.assertIn("WARNING: failed to file bead", res_bd_err.stderr)
            calls = [json.loads(line) for line in bd_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(calls), 1)

            # 3b. Retry succeeds, files the P1 bead with report/log references, and writes marker under private cache.
            res_fail1 = run_adv("r-fail1", "fail", adv_id="RUSTSEC-2026-9999")
            self.assertEqual(res_fail1.returncode, 1, res_fail1.stderr)
            calls = [json.loads(line) for line in bd_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(calls), 2)
            argv1 = calls[1]["argv"]
            self.assertIn("-C", argv1)
            self.assertEqual(argv1[argv1.index("-C") + 1], str(fake_beads_repo.resolve()))
            self.assertEqual(argv1[argv1.index("--priority") + 1], "1")
            self.assertIn("RUSTSEC-2026-9999", argv1[argv1.index("--title") + 1])
            desc1 = argv1[argv1.index("--description") + 1]
            self.assertIn("report.json", desc1)
            self.assertIn("cargo-deny-advisories.log", desc1)
            self.assertFalse((out_root / ".reported").exists())

            # 4. Repeat run with identical advisory set deduplicates (still 2 bd calls).
            res_fail2 = run_adv("r-fail2", "fail", adv_id="RUSTSEC-2026-9999")
            self.assertEqual(res_fail2.returncode, 1, res_fail2.stderr)
            calls = [json.loads(line) for line in bd_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(calls), 2)

            # 5. New advisory ID files a fresh bead (total 3 bd calls).
            res_fail3 = run_adv("r-fail3", "fail", adv_id="RUSTSEC-2026-8888")
            self.assertEqual(res_fail3.returncode, 1, res_fail3.stderr)
            calls = [json.loads(line) for line in bd_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(calls), 3)
            self.assertIn("RUSTSEC-2026-8888", calls[2]["argv"][calls[2]["argv"].index("--title") + 1])

            # 6. Unexpected non-network error fails closed with exit 1 and files a bead (total 4 bd calls).
            res_unexp = run_adv("r-unexp", "unexpected")
            self.assertEqual(res_unexp.returncode, 1, res_unexp.stderr)
            calls = [json.loads(line) for line in bd_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(calls), 4)

            # 7. Read-only --output-dir exits cleanly with code 2 (no unhandled traceback).
            ro_dir = out_root / "r-readonly"
            ro_dir.mkdir(parents=True, exist_ok=True)
            ro_dir.chmod(0o555)
            try:
                res_ro = run_adv("r-readonly", "pass")
                self.assertEqual(res_ro.returncode, 2, res_ro.stderr)
                self.assertIn("not writable", res_ro.stderr)
                self.assertNotIn("Traceback", res_ro.stderr)
            finally:
                ro_dir.chmod(0o755)

            # 8. Missing --beads-repo directory or missing `bd` binary exits 2 up front.
            bad_beads = subprocess.run(
                [
                    sys.executable,
                    str(DEPTH_LANE),
                    "--repo",
                    str(REPO_ROOT),
                    "--profile",
                    "advisories",
                    "--output-dir",
                    str(out_root / "r-bad-beads"),
                    "--file-bead",
                    "--beads-repo",
                    str(tmp / "does-not-exist"),
                ],
                env=base_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(bad_beads.returncode, 2)
            self.assertIn("--beads-repo", bad_beads.stderr)

            no_bd_bin = tmp / "no-bd-bin"
            no_bd_bin.mkdir()
            (no_bd_bin / "cargo").symlink_to(fake_cargo)
            no_bd_env = dict(base_env, PATH=str(no_bd_bin))
            res_no_bd = subprocess.run(
                [
                    sys.executable,
                    str(DEPTH_LANE),
                    "--repo",
                    str(REPO_ROOT),
                    "--profile",
                    "advisories",
                    "--output-dir",
                    str(out_root / "r-no-bd"),
                    "--file-bead",
                ],
                env=no_bd_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(res_no_bd.returncode, 2)
            self.assertIn("`bd` binary not found", res_no_bd.stderr)

    def test_private_target_dir_and_admission_locks_on_linux(self) -> None:
        if sys.platform != "linux":
            self.skipTest("Linux admission locks only apply on Linux")
        import fcntl

        mod = _load_depth_lane_module()
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            fake_home = tmp / "home"
            fake_home.mkdir()
            out_dir = tmp / "out"
            out_dir.mkdir()
            probe_code = (
                "import fcntl, hashlib, os, pathlib\n"
                "expected_target = str((pathlib.Path.home() / '.cache/tze-hud/builds/depth-lane').resolve())\n"
                "assert os.environ.get('CARGO_TARGET_DIR') == expected_target, os.environ.get('CARGO_TARGET_DIR')\n"
                "jobs = int(os.environ['CARGO_BUILD_JOBS'])\n"
                "assert int(os.environ['RUST_TEST_THREADS']) <= jobs, os.environ['RUST_TEST_THREADS']\n"
                "assert int(os.environ['LP_NUM_THREADS']) <= min(4, jobs), os.environ['LP_NUM_THREADS']\n"
                "tlock = 'target-' + hashlib.sha256(os.fsencode(pathlib.Path(expected_target))).hexdigest()[:24]\n"
                "cap = pathlib.Path.home() / '.cache/tze-hud/capacity'\n"
                "for name in (tlock, 'gpu'):\n"
                "    with open(cap / f'{name}.lock', 'r') as fh:\n"
                "        try:\n"
                "            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
                "        except BlockingIOError:\n"
                "            continue\n"
                "        raise AssertionError(f'lock {name} was not held during step')\n"
                "held_cpus = 0\n"
                "for lock_file in cap.glob('cpu-*.lock'):\n"
                "    with lock_file.open('r') as fh:\n"
                "        try:\n"
                "            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
                "        except BlockingIOError:\n"
                "            held_cpus += 1\n"
                "assert held_cpus == jobs, f'expected {jobs} cpu locks, got {held_cpus}'\n"
                "inherited = set()\n"
                "for fd in os.listdir('/proc/self/fd'):\n"
                "    if fd.isdigit() and int(fd) > 2:\n"
                "        try: inherited.add(os.readlink(f'/proc/self/fd/{fd}'))\n"
                "        except FileNotFoundError: pass\n"
                "assert str(cap / 'gpu.lock') in inherited, f'gpu.lock not inherited via pass_fds: {inherited}'\n"
                "print('admission-ok')\n"
            )
            step = mod.DepthStep(
                name="probe-gpu-cargo",
                category="gpu",
                description="verifies private target, clamping, and admission locks",
                command=[sys.executable, "-c", probe_code],
                env_overrides={},
                default_timeout_secs=30,
                uses_cargo_target=True,
                uses_gpu=True,
            )
            saved_env = {
                k: os.environ.get(k)
                for k in ("HOME", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "RUST_TEST_THREADS", "LP_NUM_THREADS")
            }
            # Empty CARGO_TARGET_DIR must still fall back to private depth-lane target,
            # and oversized thread envs must be clamped to granted slots.
            os.environ["HOME"] = str(fake_home)
            os.environ["CARGO_TARGET_DIR"] = ""
            os.environ.pop("CARGO_BUILD_TARGET_DIR", None)
            os.environ["RUST_TEST_THREADS"] = "999"
            os.environ["LP_NUM_THREADS"] = "999"
            try:
                rc, recs = mod.execute_steps(
                    [step],
                    cwd=tmp,
                    timeout_override=None,
                    dry_run=False,
                    fail_fast=False,
                    output_dir=out_dir,
                    use_admission=True,
                )
            finally:
                for k, val in saved_env.items():
                    if val is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = val

            self.assertEqual(rc, 0, recs)
            self.assertEqual(recs[0]["status"], "passed")
            log_path = Path(str(recs[0]["log_file"]))
            self.assertTrue(log_path.is_file())
            self.assertIn("admission-ok", log_path.read_text(encoding="utf-8"))

            # Verify all admission locks are released after step exits.
            cap_dir = fake_home / ".cache/tze-hud/capacity"
            for lock_file in cap_dir.glob("*.lock"):
                with lock_file.open("r") as fh:
                    fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_target_lock_name_and_constrained_envelope_target_resolution(self) -> None:
        mod = _load_depth_lane_module()
        with tempfile.TemporaryDirectory() as tmp_str:
            root = Path(tmp_str).resolve()
            rel_lock = mod.target_lock_name(root, target_dir="custom-rel")
            abs_lock = mod.target_lock_name(root, target_dir=root / "custom-rel")
            self.assertEqual(rel_lock, abs_lock)
            # Empty target_dir falls back cleanly (never hashes bare `root`).
            saved_t = os.environ.pop("CARGO_TARGET_DIR", None)
            saved_bt = os.environ.pop("CARGO_BUILD_TARGET_DIR", None)
            try:
                default_lock = mod.target_lock_name(root, target_dir=None)
                empty_lock = mod.target_lock_name(root, target_dir="")
                self.assertEqual(empty_lock, default_lock)
            finally:
                if saved_t is not None:
                    os.environ["CARGO_TARGET_DIR"] = saved_t
                if saved_bt is not None:
                    os.environ["CARGO_BUILD_TARGET_DIR"] = saved_bt

        # Verify scripts/ci/run_constrained_envelope.sh honors CARGO_TARGET_DIR via cargo metadata.
        env_script = (REPO_ROOT / "scripts/ci/run_constrained_envelope.sh").read_text(encoding="utf-8")
        self.assertIn("target_directory", env_script)
        self.assertNotIn('"$repo_root/target/release/benchmark"', env_script)


if __name__ == "__main__":
    unittest.main()
