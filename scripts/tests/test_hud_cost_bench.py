"""Unit tests for `hud_admin.py cost` and `scripts/hud_cost_bench.py` (hud-ywji8.5)."""
# test-reuse: inputs scripts/hud_cost_bench.py .claude/skills/user-test/scripts/hud_admin.py .claude/skills/user-test/scripts/hud_env.py

from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import unittest
from urllib.parse import urlparse

ROOT = Path(__file__).resolve().parents[2]
ADMIN_SCRIPT = ROOT / ".claude" / "skills" / "user-test" / "scripts" / "hud_admin.py"
BENCH_SCRIPT = ROOT / "scripts" / "hud_cost_bench.py"


class _FakeHudState:
    def __init__(self):
        self.requests: list[tuple[str, str, str | None]] = []
        self.tool_calls: list[tuple[str, dict]] = []
        self.admin_status_code = 200
        self.holdings: dict = {
            "state": "complete",
            "sources": {"scene": "available", "portals": "available"},
            "agents": [],
            "omitted_agents": 0,
            "omitted_records": 0,
            "omission_reasons": [],
        }
        self.sessions: list[dict] = []
        self.safe_mode = False
        # Real `hud_surfaces` wire shape: pipe-delimited `accepts` string.
        self.surfaces: list[dict] = [
            {"s": "zone:notification-area", "accepts": "notification", "max": 5},
            {"s": "dock:progress-bar", "params": {"progress": "number 0..1"}},
        ]
        self.portal_allowed = True
        self.delete_status = 202
        self.session_counter = 0
        self.open_sessions: set[str] = set()
        self.sessions_during_cost_sample: list[int] = []
        self.cost_samples: list[dict] = []
        self.cost_index = 0
        self.on_cost_sample = None

    def next_cost_payload(self) -> dict:
        self.sessions_during_cost_sample.append(len(self.open_sessions))
        if self.on_cost_sample is not None:
            self.on_cost_sample(self.cost_index)
        if self.cost_samples:
            idx = min(self.cost_index, len(self.cost_samples) - 1)
            self.cost_index += 1
            return self.cost_samples[idx]
        idx = self.cost_index
        self.cost_index += 1
        return {
            "version": "0.1.0",
            "sha": "95c04a75",
            "pid": 4242,
            "uptime_s": 10 + idx,
            "cost": {
                "sample_monotonic_us": (10 + idx) * 1_000_000,
                "cpu_us": 100_000 + idx * 50_000,
                "working_set_bytes": 64 * 1024 * 1024,
                "private_bytes": 32 * 1024 * 1024,
                "gpu_local_bytes": None,
                "threads": 9,
                "fine_timer_active": False,
                "timer_resolution_us": None,
                "wakeups": {
                    "main": 10 + idx * 2,
                    "compositor": 5 + idx,
                    "raw_mouse": idx * 3,
                    "excluded_os": 0,
                    "excluded_sampler": 0,
                    "by_source": {"main.frame_ready": 10 + idx * 2},
                },
                "presents": {
                    "total": idx * 2,
                    "by_display": {"PRIMARY": idx, "DEL-2": idx},
                },
                "gpu_submissions": idx * 2,
                "surface_acquisitions": idx * 2,
                "publish_to_present_ms": None,
            },
        }


def _start_fake_hud(state: _FakeHudState):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def _send_json(self, code: int, payload: dict, headers: dict[str, str] | None = None):
            body = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            sid = self.headers.get("Mcp-Session-Id")
            state.requests.append(("GET", self.path, sid))
            parsed = urlparse(self.path)
            if parsed.path != "/admin/status":
                self._send_json(404, {"error": "not found"})
                return
            if state.admin_status_code != 200:
                self._send_json(state.admin_status_code, {"error": "denied"})
                return
            if "cost_only=1" in parsed.query:
                self._send_json(200, state.next_cost_payload())
                return
            self._send_json(
                200,
                {
                    "version": "0.1.0",
                    "sha": "95c04a75",
                    "pid": 4242,
                    "uptime_s": 10,
                    "safe_mode": state.safe_mode,
                    "holdings": state.holdings,
                    "sessions": state.sessions,
                },
            )

        def do_POST(self):
            sid = self.headers.get("Mcp-Session-Id")
            state.requests.append(("POST", self.path, sid))
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length).decode("utf-8"))
            method = body.get("method")
            req_id = body.get("id", 1)
            if method == "initialize":
                state.session_counter += 1
                new_sid = f"sess-{state.session_counter}"
                state.open_sessions.add(new_sid)
                self._send_json(
                    200,
                    {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2025-06-18"}},
                    headers={"Mcp-Session-Id": new_sid},
                )
                return
            if method == "tools/call":
                params = body.get("params") or {}
                tool = params.get("name")
                args = params.get("arguments") or {}
                state.tool_calls.append((tool, args))
                if tool == "hud_surfaces":
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {"content": [{"type": "text", "text": json.dumps({"surfaces": state.surfaces})}]},
                        },
                    )
                    return
                if tool == "hud_hold":
                    if not state.portal_allowed:
                        err = {"code": "NOT_ALLOWED", "hint": "needs portal grant"}
                    else:
                        err = {"code": "NOT_HELD", "hint": "you hold nothing on portal:cost-bench"}
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "isError": True,
                                "content": [{"type": "text", "text": json.dumps(err)}],
                            },
                        },
                    )
                    return
                if tool in ("hud_publish", "hud_clear"):
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {"content": [{"type": "text", "text": json.dumps({"ok": True})}]},
                        },
                    )
                    return
            self._send_json(400, {"error": "unexpected"})

        def do_DELETE(self):
            sid = self.headers.get("Mcp-Session-Id")
            state.requests.append(("DELETE", self.path, sid))
            if state.delete_status == 202 and sid in state.open_sessions:
                state.open_sessions.remove(sid)
            self._send_json(state.delete_status, {})

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{server.server_address[1]}"


class HudCostCliAndBenchTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        cfg = Path(self._tmp.name) / ".config" / "tze-hud"
        cfg.mkdir(parents=True, mode=0o700)
        psk = cfg / "127.0.0.1.psk"
        psk.write_text("synthetic-admin-key\n", encoding="utf-8")
        psk.chmod(0o600)

    def tearDown(self):
        self._tmp.cleanup()

    def _env(self, base_url: str) -> dict[str, str]:
        env = dict(os.environ)
        env["HOME"] = self._tmp.name
        env["HUD_HOST"] = base_url
        env.pop("HUD_PSK_FILE", None)
        return env

    def test_passive_cost_text_json_and_driver_nulls(self):
        state = _FakeHudState()
        server, base_url = _start_fake_hud(state)
        try:
            proc = subprocess.run(
                [sys.executable, str(ADMIN_SCRIPT), "cost", "--seconds", "0.01"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("not reported by driver", proc.stdout)
            self.assertIn("os_res=n/a", proc.stdout)
            self.assertIn("PRIMARY=1", proc.stdout)
            self.assertIn("DEL-2=1", proc.stdout)
            self.assertIn("raw_mouse=3.00", proc.stdout)
            self.assertEqual(
                [(m, p) for m, p, _ in state.requests],
                [("GET", "/admin/status?cost_only=1"), ("GET", "/admin/status?cost_only=1")],
            )

            proc_json = subprocess.run(
                [sys.executable, str(ADMIN_SCRIPT), "cost", "--seconds", "0.01", "--json"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc_json.returncode, 0, proc_json.stderr)
            payload = json.loads(proc_json.stdout)
            self.assertEqual(payload["pid"], 4242)
            self.assertIsNone(payload["gpu_local_bytes"])
            self.assertIsNone(payload["timer_resolution_us"])
            self.assertEqual(payload["presents"], {"total": 2, "by_display": {"PRIMARY": 1, "DEL-2": 1}})
            self.assertEqual(payload["wakeups"]["raw_mouse"], 3)
            self.assertEqual(payload["gpu_submissions"], 2)
        finally:
            server.shutdown()
            server.server_close()

    def test_passive_and_bench_reject_invalid_seconds_pid_malformed_and_backwards(self):
        state = _FakeHudState()
        server, base_url = _start_fake_hud(state)
        try:
            for bad in ("0", "-1", "nan", "inf"):
                for cmd in (
                    [sys.executable, str(ADMIN_SCRIPT), "cost", "--seconds", bad],
                    [sys.executable, str(BENCH_SCRIPT), "--seconds", bad, "--settle-seconds", "0"],
                ):
                    p = subprocess.run(cmd, env=self._env(base_url), capture_output=True, text=True, check=False)
                    self.assertEqual(p.returncode, 2, f"{cmd}: {p.stderr}")
                    self.assertIn("finite", p.stderr)

            # PID change rejected.
            p0, p1 = state.next_cost_payload(), state.next_cost_payload()
            p1["pid"] = 9999
            state.cost_samples, state.cost_index = [p0, p1], 0
            p = subprocess.run(
                [sys.executable, str(ADMIN_SCRIPT), "cost", "--seconds", "0.01"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p.returncode, 2)
            self.assertIn("restarted", p.stderr)

            # Missing "cost" key rejected cleanly (no raw KeyError traceback).
            state.cost_samples, state.cost_index = [{"pid": 4242}, {"pid": 4242}], 0
            p = subprocess.run(
                [sys.executable, str(ADMIN_SCRIPT), "cost", "--seconds", "0.01"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p.returncode, 2)
            self.assertIn("malformed", p.stderr)
            self.assertNotIn("Traceback", p.stderr)

            # Backwards gpu_submissions and vanished by_display/by_source keys rejected in both tools.
            for mutate in (
                lambda b: b["cost"].__setitem__("gpu_submissions", 0),
                lambda b: b["cost"]["presents"]["by_display"].pop("DEL-2"),
                lambda b: b["cost"]["wakeups"]["by_source"].pop("main.frame_ready"),
            ):
                state.cost_samples, state.cost_index = [], 1
                a, b = state.next_cost_payload(), state.next_cost_payload()
                mutate(b)
                state.cost_samples, state.cost_index = [a, b], 0
                p = subprocess.run(
                    [sys.executable, str(ADMIN_SCRIPT), "cost", "--seconds", "0.01"],
                    env=self._env(base_url),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(p.returncode, 2, p.stderr)
                self.assertIn("backwards", p.stderr)

                state.cost_samples, state.cost_index = [a, b], 0
                pb = subprocess.run(
                    [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0"],
                    env=self._env(base_url),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(pb.returncode, 1, pb.stderr)
                self.assertIn("backwards", pb.stderr)
        finally:
            server.shutdown()
            server.server_close()

    def test_benchmark_preflight_refuses_incomplete_safe_mode_and_non_admin(self):
        state = _FakeHudState()
        server, base_url = _start_fake_hud(state)
        try:
            # Incomplete holdings refused even with --allow-busy.
            state.holdings["state"] = "partial"
            state.holdings["sources"]["scene"] = "busy"
            proc = subprocess.run(
                [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0", "--allow-busy"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("incomplete", proc.stderr)
            self.assertEqual([(m, p) for m, p, _ in state.requests], [("GET", "/admin/status?cpu=0")])
            self.assertEqual(state.session_counter, 0)

            # safe_mode refused before opening any MCP session.
            state.holdings["state"] = "complete"
            state.holdings["sources"]["scene"] = "available"
            state.safe_mode = True
            proc = subprocess.run(
                [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("safe mode", proc.stderr)
            self.assertEqual(state.session_counter, 0)

            # Non-admin 403 refused before opening any MCP session.
            state.safe_mode = False
            state.admin_status_code = 403
            proc = subprocess.run(
                [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 2)
            self.assertIn("admin", proc.stderr)
            self.assertEqual(state.session_counter, 0)
        finally:
            server.shutdown()
            server.server_close()

    def test_benchmark_row1_is_unscoped_pipe_accepts_and_contaminated_table(self):
        state = _FakeHudState()
        # Pipe-delimited `accepts` string with multiple types (real runtime format).
        state.surfaces = [
            {"s": "zone:mixed", "accepts": "text|notification", "max": 5},
            {"s": "dock:progress-bar", "params": {"progress": "number 0..1"}},
        ]
        state.sessions = [{"agent": "claude", "label": "live", "holdings": 1}]
        server, base_url = _start_fake_hud(state)
        try:
            refused = subprocess.run(
                [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(refused.returncode, 2)
            self.assertIn("--allow-busy", refused.stderr)
            self.assertEqual(state.session_counter, 0)

            # Human-readable contaminated table + Row 1 unscoped + explicit notification type.
            table_proc = subprocess.run(
                [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0", "--allow-busy"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(table_proc.returncode, 0, table_proc.stderr)
            self.assertIn("WARNING: CONTAMINATED", table_proc.stdout)
            self.assertIn("dormant empty*", table_proc.stdout)
            self.assertIn("* contaminated measurement", table_proc.stdout)
            self.assertIn("not reported by driver", table_proc.stdout)
            # First two cost_only samples belong to Row 1 and ran with 0 open MCP sessions.
            self.assertEqual(state.sessions_during_cost_sample[:2], [0, 0])
            # Remaining samples (Rows 2-4) ran inside the single disposable session.
            self.assertEqual(state.sessions_during_cost_sample[2:], [1, 1, 1, 1, 1, 1])
            notif_pub = [a for t, a in state.tool_calls if t == "hud_publish" and a.get("surface") == "zone:mixed"]
            self.assertEqual(len(notif_pub), 1)
            self.assertEqual(notif_pub[0]["content"]["type"], "notification")
            self.assertEqual(state.session_counter, 1)
            self.assertEqual(state.open_sessions, set())
        finally:
            server.shutdown()
            server.server_close()

    def test_benchmark_permission_failures_block_publish_and_clean_up_session(self):
        cases = [
            ("portal", True, [{"s": "zone:notification-area", "accepts": "notification"}, {"s": "dock:progress-bar", "params": {"progress": "number 0..1"}}], False, "NOT_ALLOWED"),
            ("notif", False, [{"s": "zone:subtitle", "accepts": "text"}, {"s": "dock:progress-bar", "params": {"progress": "number 0..1"}}], True, "notification zone"),
            ("dock", False, [{"s": "zone:notification-area", "accepts": "notification"}], True, "dock widget"),
        ]
        for label, _, surfaces, portal_ok, expected_err in cases:
            with self.subTest(case=label):
                state = _FakeHudState()
                state.surfaces = surfaces
                state.portal_allowed = portal_ok
                server, base_url = _start_fake_hud(state)
                try:
                    proc = subprocess.run(
                        [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0"],
                        env=self._env(base_url),
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 2, proc.stderr)
                    self.assertIn(expected_err, proc.stderr)
                    self.assertFalse(any(t == "hud_publish" for t, _ in state.tool_calls))
                    self.assertEqual(state.session_counter, 1)
                    self.assertEqual(state.open_sessions, set())
                    self.assertTrue(any(m == "DELETE" and p == "/mcp" for m, p, _ in state.requests))
                finally:
                    server.shutdown()
                    server.server_close()

    def test_benchmark_reports_cleanup_failure_visibly(self):
        state = _FakeHudState()
        state.delete_status = 500
        server, base_url = _start_fake_hud(state)
        try:
            proc = subprocess.run(
                [sys.executable, str(BENCH_SCRIPT), "--seconds", "0.01", "--settle-seconds", "0"],
                env=self._env(base_url),
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 1)
            self.assertIn("CLEANUP FAILED", proc.stderr)
            self.assertIn("not reported by driver", proc.stdout)
            self.assertIn("n/a", proc.stdout)
        finally:
            server.shutdown()
            server.server_close()

    def test_sigint_through_hud_admin_cost_benchmark_runs_delete_cleanup(self):
        state = _FakeHudState()
        # Trigger SIGINT on cost sample index 2 (start of Row 2, AFTER session.open() + Row 2 publishes).
        row2_sample = threading.Event()
        state.on_cost_sample = lambda idx: row2_sample.set() if idx == 2 else None
        server, base_url = _start_fake_hud(state)
        proc = None
        try:
            proc = subprocess.Popen(
                [sys.executable, str(ADMIN_SCRIPT), "cost", "--benchmark", "--seconds", "0.2"],
                env=self._env(base_url),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            self.assertTrue(row2_sample.wait(timeout=10), "benchmark did not reach Row 2 sample")
            proc.send_signal(signal.SIGINT)
            _, stderr = proc.communicate(timeout=5)
            self.assertEqual(proc.returncode, 130, stderr)
            self.assertIn("SIGINT", stderr)
            self.assertEqual(state.session_counter, 1)
            self.assertEqual(state.open_sessions, set())
            self.assertTrue(any(m == "DELETE" and p == "/mcp" for m, p, _ in state.requests))
        finally:
            if proc is not None and proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            if proc is not None:
                if proc.stdout:
                    proc.stdout.close()
                if proc.stderr:
                    proc.stderr.close()
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
