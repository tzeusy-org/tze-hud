#!/usr/bin/env python3
from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


MODULE_PATH = Path(__file__).with_name("report_telemetry_trend.py")
SPEC = importlib.util.spec_from_file_location("report_telemetry_trend", MODULE_PATH)
assert SPEC is not None
report_telemetry_trend = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
sys.modules[SPEC.name] = report_telemetry_trend
SPEC.loader.exec_module(report_telemetry_trend)

trend = report_telemetry_trend


def _latency_result(session: str, metric: str, observed_us: int, passed: bool = True) -> dict:
    return {
        "session": session,
        "metric": metric,
        "percentile": 99.0,
        "observed_us": observed_us,
        "effective_budget_us": 8300,
        "pass": passed,
    }


def _counter_result(session: str, metric: str, observed: int, passed: bool = True) -> dict:
    return {
        "session": session,
        "metric": metric,
        "observed": observed,
        "budget": 0,
        "pass": passed,
    }


def _report(results: list[dict]) -> dict:
    return {
        "schema": trend.GATE_SCHEMA,
        "results": results,
        "failures": [],
        "verdict": "pass",
    }


class ComputeDeltasTests(unittest.TestCase):
    def test_latency_delta_and_pct(self) -> None:
        previous = _report([_latency_result("steady_state_render", "frame_time_p99", 14100)])
        current = _report([_latency_result("steady_state_render", "frame_time_p99", 14800)])
        deltas = trend.compute_deltas(current, previous)
        self.assertEqual(len(deltas), 1)
        entry = deltas[0]
        self.assertEqual(entry["previous"], 14100)
        self.assertEqual(entry["current"], 14800)
        self.assertEqual(entry["delta"], 700)
        self.assertEqual(entry["pct"], "+5.0%")
        self.assertEqual(entry["unit"], "us")
        self.assertTrue(entry["within_budget"])

    def test_render_line_for_latency(self) -> None:
        previous = _report([_latency_result("steady_state_render", "frame_time_p99", 14100)])
        current = _report([_latency_result("steady_state_render", "frame_time_p99", 14800)])
        line = trend.render_line(trend.compute_deltas(current, previous)[0])
        self.assertEqual(
            line,
            "steady_state_render.frame_time_p99: 14100us -> 14800us "
            "(+700us, +5.0%, within budget)",
        )

    def test_negative_delta_improvement(self) -> None:
        previous = _report([_latency_result("high_mutation", "frame_time_p99", 2000)])
        current = _report([_latency_result("high_mutation", "frame_time_p99", 1800)])
        entry = trend.compute_deltas(current, previous)[0]
        self.assertEqual(entry["delta"], -200)
        self.assertEqual(entry["pct"], "-10.0%")
        line = trend.render_line(entry)
        self.assertIn("2000us -> 1800us (-200us, -10.0%", line)

    def test_unchanged_value_is_plus_zero(self) -> None:
        previous = _report([_latency_result("steady_state_render", "frame_time_p99", 5000)])
        current = _report([_latency_result("steady_state_render", "frame_time_p99", 5000)])
        entry = trend.compute_deltas(current, previous)[0]
        self.assertEqual(entry["delta"], 0)
        self.assertEqual(entry["pct"], "+0.0%")

    def test_counter_zero_baseline_creep_pct_is_na(self) -> None:
        # 0 -> 2 has no meaningful percentage; absolute delta carries the signal.
        previous = _report([_counter_result("steady_state_render", "scene_lock_misses", 0)])
        current = _report(
            [_counter_result("steady_state_render", "scene_lock_misses", 2, passed=False)]
        )
        entry = trend.compute_deltas(current, previous)[0]
        self.assertEqual(entry["delta"], 2)
        self.assertEqual(entry["pct"], "n/a")
        self.assertFalse(entry["within_budget"])
        line = trend.render_line(entry)
        self.assertIn("0 -> 2 (+2, n/a, OVER BUDGET)", line)

    def test_new_metric_without_prior_value(self) -> None:
        previous = _report([])
        current = _report([_latency_result("steady_state_render", "frame_time_p99", 5000)])
        entry = trend.compute_deltas(current, previous)[0]
        self.assertIsNone(entry["previous"])
        self.assertIsNone(entry["delta"])
        self.assertIsNone(entry["pct"])
        line = trend.render_line(entry)
        self.assertEqual(
            line,
            "steady_state_render.frame_time_p99: 5000us "
            "(no prior value, within budget)",
        )

    def test_untracked_metric_is_skipped(self) -> None:
        # input_to_local_ack_p99 is tracked; a hypothetical untracked metric is not.
        previous = _report([_counter_result("steady_state_render", "lease_violations", 0)])
        current = _report([_counter_result("steady_state_render", "lease_violations", 0)])
        self.assertEqual(trend.compute_deltas(current, previous), [])

    def test_results_sorted_by_session_then_metric(self) -> None:
        previous = _report(
            [
                _latency_result("steady_state_render", "frame_time_p99", 100),
                _latency_result("high_mutation", "frame_time_p99", 100),
            ]
        )
        current = _report(
            [
                _latency_result("steady_state_render", "frame_time_p99", 110),
                _latency_result("high_mutation", "frame_time_p99", 120),
            ]
        )
        deltas = trend.compute_deltas(current, previous)
        self.assertEqual(
            [(d["session"], d["metric"]) for d in deltas],
            [
                ("high_mutation", "frame_time_p99"),
                ("steady_state_render", "frame_time_p99"),
            ],
        )


class MarkdownAndIndexTests(unittest.TestCase):
    def test_markdown_table_contains_header_and_rows(self) -> None:
        previous = _report([_latency_result("steady_state_render", "frame_time_p99", 14100)])
        current = _report([_latency_result("steady_state_render", "frame_time_p99", 14800)])
        table = trend.render_markdown_table(trend.compute_deltas(current, previous))
        self.assertIn("| Session | Metric | Previous | Current | Delta | % | Budget |", table)
        self.assertIn("| steady_state_render | frame_time_p99 | 14100us | 14800us |", table)
        self.assertIn("+5.0%", table)

    def test_index_results_tolerates_malformed(self) -> None:
        report = {"schema": trend.GATE_SCHEMA, "results": "not-a-list"}
        self.assertEqual(trend.index_results(report), {})

    def test_observed_value_rejects_bool(self) -> None:
        self.assertIsNone(trend.observed_value({"observed": True}))
        self.assertEqual(trend.observed_value({"observed": 0}), 0)
        self.assertEqual(trend.observed_value({"observed_us": 5}), 5)


class MainEntrypointTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.current = root / "current.json"
        self.baseline = root / "baseline.json"
        self.summary = root / "summary.md"

    def _write_latency(self, path: Path, observed: int) -> None:
        report = _report([_latency_result("steady_state_render", "frame_time_p99", observed)])
        path.write_text(json.dumps(report), encoding="utf-8")

    def _run_main(self, *options: str) -> int:
        return trend.main(
            ["--current", str(self.current), *options],
            environ={"GITHUB_STEP_SUMMARY": str(self.summary)},
        )

    def _assert_no_baseline(self, *options: str) -> None:
        self.assertEqual(self._run_main(*options), 0)
        notice = self.summary.read_text(encoding="utf-8")
        self.assertIn("No main-pinned Windows performance baseline available", notice)
        self.assertNotIn("| Session |", notice)
        self.summary.unlink()

    def test_no_baseline_arg_exits_zero(self) -> None:
        # Exercise the command's default argv and environment wiring once.
        self._write_latency(self.current, 5000)
        run = subprocess.run(
            [sys.executable, str(MODULE_PATH), "--current", str(self.current)],
            env={**os.environ, "GITHUB_STEP_SUMMARY": str(self.summary)},
            capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(run.returncode, 0, run.stderr)
        notice = "No main-pinned Windows performance baseline available"
        self.assertIn(notice, run.stdout)
        self.assertIn(notice, self.summary.read_text(encoding="utf-8"))

    def test_baseline_arg_points_to_missing_file_exits_zero(self) -> None:
        self._write_latency(self.current, 5000)
        self._assert_no_baseline("--baseline", str(self.baseline))

    def test_full_run_against_baseline_writes_table(self) -> None:
        self._write_latency(self.baseline, 14100)
        self._write_latency(self.current, 14800)
        self.assertEqual(self._run_main("--baseline", str(self.baseline)), 0)
        text = self.summary.read_text(encoding="utf-8")
        self.assertIn("14100us | 14800us", text)
        self.assertIn("+5.0%", text)

    def test_bad_optional_baseline_is_informational(self) -> None:
        valid = _report([_latency_result("steady_state_render", "frame_time_p99", 5000)])
        self.current.write_text(json.dumps(valid), encoding="utf-8")
        for payload in (
            b"\xff",
            b"{",
            b"{}",
            json.dumps({**valid, "verdict": "fail"}).encode(),
            json.dumps({**valid, "failures": ["over budget"]}).encode(),
            json.dumps({**valid, "results": None}).encode(),
        ):
            with self.subTest(payload=payload):
                self.baseline.write_bytes(payload)
                self._assert_no_baseline("--baseline", str(self.baseline))

    def test_bad_current_report_remains_fatal(self) -> None:
        self.current.write_bytes(b"\xff")
        self.baseline.write_text(json.dumps(_report([])), encoding="utf-8")
        with self.assertRaisesRegex(SystemExit, "current.json: invalid JSON"):
            self._run_main("--baseline", str(self.baseline))
        self.assertFalse(self.summary.exists())

    def test_invalid_optional_number_suppresses_all_trend_deltas(self) -> None:
        latency = _latency_result("steady_state_render", "frame_time_p99", 5000)
        counter = _counter_result("steady_state_render", "scene_lock_misses", 0)
        self.current.write_text(json.dumps(_report([latency, counter])), encoding="utf-8")
        for field, value in (
            ("observed_us", float("nan")),
            ("observed_us", float("inf")),
            ("observed_us", float("-inf")),
            ("observed", 10**400),
        ):
            with self.subTest(field=field, value=value):
                results = [
                    {**item, field: value} if field in item else item
                    for item in (latency, counter)
                ]
                self.baseline.write_text(json.dumps(_report(results)), encoding="utf-8")
                self._assert_no_baseline("--baseline", str(self.baseline))

    def test_previous_alias_still_accepted(self) -> None:
        self._write_latency(self.baseline, 14100)
        self._write_latency(self.current, 14800)
        self.assertEqual(self._run_main("--previous", str(self.baseline)), 0)
        self.assertIn("14100us | 14800us", self.summary.read_text(encoding="utf-8"))


class LoadReportTests(unittest.TestCase):
    def test_rejects_wrong_schema(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "wrong.json"
            path.write_text(json.dumps({"schema": "something.else", "results": []}), encoding="utf-8")
            with self.assertRaises(SystemExit) as raised:
                trend.load_report(path)
            self.assertIn("unexpected schema", str(raised.exception))

    def test_missing_file_reports_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaises(SystemExit) as raised:
                trend.load_report(Path(directory) / "missing.json")
            self.assertIn("unable to read", str(raised.exception))


if __name__ == "__main__":
    unittest.main()
