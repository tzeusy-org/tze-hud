#!/usr/bin/env python3
"""Four-row HUD cost benchmark driver (invoked by `hud_admin.py cost --benchmark`).

Preflights `GET /admin/status?cpu=0` before opening any MCP scope:
- Refuses incomplete holdings even with `--allow-busy`.
- Refuses existing holdings or live sessions unless `--allow-busy` is passed
  (marking every row contaminated).
- Opens one disposable scoped MCP session, verifies effective permissions for
  the actual notification zone, dock widget, and portal before publishing
  anything, runs all four rows, and always attempts `DELETE /mcp` cleanup with
  visible failure reporting on error or SIGINT.
"""

from __future__ import annotations

import argparse
import json
import math
import os
from pathlib import Path
import re
import signal
import sys
import time
import urllib.error
import urllib.request
from typing import Any, Callable

_SKILL_SCRIPTS = Path(__file__).resolve().parents[1] / ".claude" / "skills" / "user-test" / "scripts"
if str(_SKILL_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(_SKILL_SCRIPTS))

import hud_env  # noqa: E402


ROW_NAMES = (
    "dormant empty",
    "dormant with content",
    "portal streaming",
    "widget animating",
)
PORTAL_ID = "cost-bench"
NOTIF_KEY = "cost-bench"
HTTP_TIMEOUT = 15.0
CLEANUP_TIMEOUT = 10.0


class BenchError(RuntimeError):
    def __init__(self, message: str, exit_code: int = 1):
        super().__init__(message)
        self.exit_code = exit_code


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def _opener() -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(NoRedirect())


def admin_get_json(base_url: str, psk: str, path: str, *, timeout: float = HTTP_TIMEOUT) -> dict[str, Any]:
    req = urllib.request.Request(
        base_url + path,
        headers={"Authorization": f"Bearer {psk}", "Accept": "application/json"},
        method="GET",
    )
    try:
        with _opener().open(req, timeout=timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as err:
        code = err.code
        err.close()
        if code in (401, 403):
            raise BenchError(f"admin access required for {path} (HTTP {code})", exit_code=2) from None
        raise BenchError(f"GET {path} failed (HTTP {code})", exit_code=1) from None
    except (OSError, ValueError) as err:
        raise BenchError(f"GET {path} failed: {err}", exit_code=1) from None
    if not isinstance(data, dict):
        raise BenchError(f"GET {path} returned non-object JSON", exit_code=1)
    return data


def _holdings_complete(holdings: Any) -> bool:
    if not isinstance(holdings, dict):
        return False
    if holdings.get("state") != "complete":
        return False
    sources = holdings.get("sources")
    if not isinstance(sources, dict):
        return False
    if sources.get("scene") != "available":
        return False
    if sources.get("portals") not in ("available", "not_configured"):
        return False
    if holdings.get("omitted_records") != 0 or holdings.get("omitted_agents") != 0:
        return False
    return isinstance(holdings.get("agents"), list)


def preflight_status(status: dict[str, Any], *, allow_busy: bool) -> bool:
    """Validate preflight `/admin/status?cpu=0` before creating any MCP session.

    Returns `contaminated` (`True` iff busy and `allow_busy` was passed).
    """
    holdings = status.get("holdings")
    if not _holdings_complete(holdings):
        state = holdings.get("state") if isinstance(holdings, dict) else "missing"
        raise BenchError(
            f"refusing benchmark: holdings diagnostic is incomplete (state={state!r}); "
            "even --allow-busy requires complete holdings",
            exit_code=2,
        )
    if status.get("safe_mode") is True:
        raise BenchError("refusing benchmark: HUD is in safe mode (paused)", exit_code=2)
    sessions = status.get("sessions")
    if not isinstance(sessions, list):
        raise BenchError("refusing benchmark: /admin/status missing sessions list", exit_code=2)
    agents = holdings["agents"]
    busy_reasons: list[str] = []
    if agents:
        busy_reasons.append(f"{len(agents)} agent holding(s)")
    if sessions:
        busy_reasons.append(f"{len(sessions)} active MCP session(s)")
    if busy_reasons:
        detail = " and ".join(busy_reasons)
        if not allow_busy:
            raise BenchError(
                f"refusing benchmark: HUD is busy ({detail}); clear live work or pass --allow-busy",
                exit_code=2,
            )
        return True
    return False


class DisposableMcpSession:
    """Single disposable scoped MCP session with mandatory DELETE /mcp cleanup."""

    def __init__(self, mcp_url: str, psk: str):
        self.mcp_url = mcp_url
        self.psk = psk
        self.session_id: str | None = None
        self._req_id = 0

    def _next_id(self) -> int:
        self._req_id += 1
        return self._req_id

    def open(self) -> str:
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": self._next_id(),
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "hud-cost-bench", "version": "1"},
                    "_meta": {"tze-hud/label": "cost-bench", "tze-hud/project": "cost-bench"},
                },
            }
        ).encode("utf-8")
        req = urllib.request.Request(self.mcp_url, data=body, method="POST")
        req.add_unredirected_header("Authorization", f"Bearer {self.psk}")
        req.add_header("Content-Type", "application/json")
        req.add_header("Accept", "application/json, text/event-stream")
        try:
            with _opener().open(req, timeout=HTTP_TIMEOUT) as resp:
                sid = resp.headers.get("Mcp-Session-Id") or None
                reply = json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as err:
            code = err.code
            err.close()
            raise BenchError(f"MCP initialize failed (HTTP {code})", exit_code=2 if code in (401, 403) else 1) from None
        except (OSError, ValueError) as err:
            raise BenchError(f"MCP initialize failed: {err}", exit_code=1) from None
        if not sid or not isinstance(reply, dict) or not isinstance(reply.get("result"), dict):
            raise BenchError("MCP initialize did not establish a scoped session", exit_code=1)
        self.session_id = sid
        return sid

    def call_tool(self, name: str, arguments: dict[str, Any]) -> tuple[bool, dict[str, Any]]:
        """Call one MCP tool in this scope. Returns `(ok, decoded_payload)`."""
        if not self.session_id:
            raise BenchError("MCP session is not open", exit_code=1)
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": self._next_id(),
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }
        ).encode("utf-8")
        req = urllib.request.Request(self.mcp_url, data=body, method="POST")
        req.add_unredirected_header("Authorization", f"Bearer {self.psk}")
        req.add_unredirected_header("Mcp-Session-Id", self.session_id)
        req.add_header("Content-Type", "application/json")
        req.add_header("Accept", "application/json, text/event-stream")
        try:
            with _opener().open(req, timeout=HTTP_TIMEOUT) as resp:
                envelope = json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as err:
            code = err.code
            err.close()
            raise BenchError(f"MCP {name} failed (HTTP {code})", exit_code=1) from None
        except (OSError, ValueError) as err:
            raise BenchError(f"MCP {name} failed: {err}", exit_code=1) from None
        if "error" in envelope:
            return False, envelope["error"]
        result = envelope.get("result") or {}
        content = result.get("content") or []
        decoded = json.loads(content[0]["text"]) if content else {}
        return (not bool(result.get("isError"))), decoded

    def close(self) -> str | None:
        """Attempt `DELETE /mcp`. Returns `None` on success or an error string on failure."""
        if not self.session_id:
            return None
        sid = self.session_id
        req = urllib.request.Request(self.mcp_url, method="DELETE")
        req.add_unredirected_header("Authorization", f"Bearer {self.psk}")
        req.add_unredirected_header("Mcp-Session-Id", sid)
        req.add_header("Accept", "application/json, text/event-stream")
        try:
            with _opener().open(req, timeout=CLEANUP_TIMEOUT) as resp:
                status = resp.status
                resp.read()
        except urllib.error.HTTPError as err:
            code = err.code
            err.close()
            if code == 404:
                self.session_id = None
                return None
            return f"DELETE /mcp returned HTTP {code} for session {sid}"
        except OSError as err:
            return f"DELETE /mcp failed ({type(err).__name__}: {err}) for session {sid}"
        if status == 202:
            self.session_id = None
            return None
        return f"DELETE /mcp returned unexpected HTTP {status} for session {sid}"


def _pick_dock_target(surfaces: list[dict[str, Any]]) -> tuple[str, str, float, float, bool] | None:
    """Choose an allowed dock widget and numeric param `(surface, param, lo, hi, is_int)`."""
    dock_entries = [s for s in surfaces if isinstance(s.get("s"), str) and s["s"].startswith("dock:")]
    dock_entries.sort(key=lambda s: (0 if s["s"] == "dock:progress-bar" else 1, s["s"]))
    for entry in dock_entries:
        params = entry.get("params")
        if not isinstance(params, dict):
            continue
        names = sorted(params, key=lambda n: (0 if n == "progress" else 1, n))
        for pname in names:
            spec = params[pname]
            if not isinstance(spec, str):
                continue
            m = re.match(r"^(number|integer)(?:\s+(-?\d+(?:\.\d+)?)\.\.(-?\d+(?:\.\d+)?))?$", spec)
            if m:
                is_int = m.group(1) == "integer"
                lo = float(m.group(2)) if m.group(2) is not None else 0.0
                hi = float(m.group(3)) if m.group(3) is not None else (100.0 if is_int else 1.0)
                return entry["s"], pname, lo, hi, is_int
    return None


def verify_permissions(session: DisposableMcpSession) -> tuple[str, tuple[str, str, float, float, bool]]:
    """Verify effective permissions for notification zone, dock widget, and portal before publishing."""
    ok, payload = session.call_tool("hud_surfaces", {})
    if not ok or not isinstance(payload.get("surfaces"), list):
        raise BenchError(f"permission check failed: hud_surfaces returned {payload}", exit_code=2)
    surfaces = payload["surfaces"]

    notif_zones = [
        s["s"]
        for s in surfaces
        if isinstance(s.get("s"), str)
        and s["s"].startswith("zone:")
        and isinstance(s.get("accepts"), str)
        and "notification" in s["accepts"].split("|")
    ]
    notif_zones.sort(key=lambda z: (0 if z == "zone:notification-area" else 1, z))
    if not notif_zones:
        raise BenchError(
            "permission check failed: no allowed notification zone in hud_surfaces "
            "(needs grant for a notification zone, e.g. zone:notification-area)",
            exit_code=2,
        )

    dock_target = _pick_dock_target(surfaces)
    if dock_target is None:
        raise BenchError(
            "permission check failed: no allowed animatable dock widget in hud_surfaces "
            "(needs dock grant, e.g. dock:progress-bar)",
            exit_code=2,
        )

    # Probe effective portal permission via non-mutating hud_hold on our unattached bench portal.
    # Runtime checks `check_allowed` + `check_not_safe_mode` + portal availability before `NOT_HELD`.
    portal_ok, portal_payload = session.call_tool(
        "hud_hold", {"surface": f"portal:{PORTAL_ID}", "ttl_ms": 1000}
    )
    if portal_ok or portal_payload.get("code") != "NOT_HELD":
        code = portal_payload.get("code") if isinstance(portal_payload, dict) else "UNKNOWN"
        hint = portal_payload.get("hint") if isinstance(portal_payload, dict) else str(portal_payload)
        raise BenchError(
            f"permission check failed for portal:{PORTAL_ID} ({code}: {hint})",
            exit_code=2,
        )

    return notif_zones[0], dock_target


def diff_cost(row_name: str, s0: dict[str, Any], s1: dict[str, Any], *, contaminated: bool) -> dict[str, Any]:
    if not isinstance(s0, dict) or not isinstance(s1, dict) or "pid" not in s0 or "pid" not in s1:
        raise BenchError(f"row {row_name!r}: malformed /admin/status?cost_only=1 payload", exit_code=1)
    if s0.get("pid") != s1.get("pid"):
        raise BenchError(
            f"row {row_name!r}: HUD PID changed during sample ({s0.get('pid')} -> {s1.get('pid')})",
            exit_code=1,
        )
    c0, c1 = s0.get("cost"), s1.get("cost")
    if not isinstance(c0, dict) or not isinstance(c1, dict):
        raise BenchError(f"row {row_name!r}: missing or malformed cost object", exit_code=1)
    try:
        dt_us = c1["sample_monotonic_us"] - c0["sample_monotonic_us"]
        if dt_us <= 0:
            raise BenchError(f"row {row_name!r}: sample_monotonic_us did not advance ({dt_us})", exit_code=1)
        dt_s = dt_us / 1e6

        cpu_pct: float | None = None
        if c0["cpu_us"] is not None and c1["cpu_us"] is not None:
            d_cpu = c1["cpu_us"] - c0["cpu_us"]
            if d_cpu < 0:
                raise BenchError(f"row {row_name!r}: cpu_us moved backwards", exit_code=1)
            cpu_pct = (d_cpu / dt_us) * 100.0

        w0, w1 = c0["wakeups"], c1["wakeups"]
        dw: dict[str, int] = {}
        for key in ("main", "compositor", "raw_mouse", "excluded_os", "excluded_sampler"):
            delta = w1[key] - w0[key]
            if delta < 0:
                raise BenchError(f"row {row_name!r}: wakeups.{key} moved backwards", exit_code=1)
            dw[key] = delta
        by_src: dict[str, int] = {}
        w0_src, w1_src = w0["by_source"], w1["by_source"]
        for key in w0_src.keys() | w1_src.keys():
            delta = w1_src.get(key, 0) - w0_src.get(key, 0)
            if delta < 0:
                raise BenchError(f"row {row_name!r}: wakeups.by_source.{key} moved backwards", exit_code=1)
            if delta > 0:
                by_src[key] = delta

        p0, p1 = c0["presents"], c1["presents"]
        dp_total = p1["total"] - p0["total"]
        if dp_total < 0:
            raise BenchError(f"row {row_name!r}: presents.total moved backwards", exit_code=1)
        dp_by_display: dict[str, int] = {}
        p0_disp, p1_disp = p0["by_display"], p1["by_display"]
        for key in p0_disp.keys() | p1_disp.keys():
            delta = p1_disp.get(key, 0) - p0_disp.get(key, 0)
            if delta < 0:
                raise BenchError(f"row {row_name!r}: presents.by_display.{key} moved backwards", exit_code=1)
            dp_by_display[key] = delta

        gpu_sub = c1["gpu_submissions"] - c0["gpu_submissions"]
        surf_acq = c1["surface_acquisitions"] - c0["surface_acquisitions"]
        if gpu_sub < 0 or surf_acq < 0:
            raise BenchError(f"row {row_name!r}: GPU counter moved backwards", exit_code=1)

        return {
            "row": row_name,
            "contaminated": contaminated,
            "pid": s1["pid"],
            "seconds": round(dt_s, 3),
            "cpu_pct": None if cpu_pct is None else round(cpu_pct, 2),
            "working_set_bytes": c1["working_set_bytes"],
            "private_bytes": c1["private_bytes"],
            "gpu_local_bytes": c1["gpu_local_bytes"],
            "threads": c1["threads"],
            "fine_timer_active": c1["fine_timer_active"],
            "timer_resolution_us": c1["timer_resolution_us"],
            "wakeups": dw,
            "wakeups_per_s": {k: round(dw[k] / dt_s, 2) for k in ("main", "compositor", "raw_mouse")},
            "wakeups_by_source": by_src,
            "presents": {"total": dp_total, "by_display": dp_by_display},
            "presents_per_s": round(dp_total / dt_s, 2),
            "gpu_submissions": gpu_sub,
            "surface_acquisitions": surf_acq,
        }
    except (KeyError, TypeError, AttributeError) as err:
        raise BenchError(f"row {row_name!r}: malformed cost payload ({err})", exit_code=1) from None


def _must_tool(session: DisposableMcpSession, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    ok, payload = session.call_tool(name, arguments)
    if not ok:
        raise BenchError(f"MCP {name} failed: {payload}", exit_code=1)
    return payload


def _sample_row(
    base_url: str,
    psk: str,
    row_name: str,
    seconds: float,
    *,
    contaminated: bool,
    driver: Callable[[float], None] | None = None,
) -> dict[str, Any]:
    s0 = admin_get_json(base_url, psk, "/admin/status?cost_only=1")
    if driver is None:
        time.sleep(seconds)
    else:
        driver(seconds)
    s1 = admin_get_json(base_url, psk, "/admin/status?cost_only=1")
    return diff_cost(row_name, s0, s1, contaminated=contaminated)


def _fmt_mib(value: int | None, *, none_text: str = "n/a") -> str:
    if value is None:
        return none_text
    return f"{value / 1048576:.1f} MiB"


def format_table(report: dict[str, Any]) -> str:
    lines: list[str] = []
    if report["contaminated"]:
        lines.append("WARNING: CONTAMINATED — existing HUD holdings or sessions were active (--allow-busy).")
    header = (
        f"{'Row':<22} {'CPU%':>6} {'WS':>10} {'Priv':>10} {'GPU Local':>22} "
        f"{'Thr':>4} {'Timer':>14} {'Wake/s (m/c/rm)':>18} {'Pres/s':>7}"
    )
    lines.append(header)
    lines.append("-" * len(header))
    for row in report["rows"]:
        label = f"{row['row']}*" if row["contaminated"] else row["row"]
        cpu = "n/a" if row["cpu_pct"] is None else f"{row['cpu_pct']:.2f}%"
        ws = _fmt_mib(row["working_set_bytes"])
        priv = _fmt_mib(row["private_bytes"])
        gpu = _fmt_mib(row["gpu_local_bytes"], none_text="not reported by driver")
        thr = "n/a" if row["threads"] is None else str(row["threads"])
        tmr_res = "n/a" if row["timer_resolution_us"] is None else f"{row['timer_resolution_us']}us"
        tmr = f"{'1ms' if row['fine_timer_active'] else 'off'}/{tmr_res}"
        wps = row["wakeups_per_s"]
        wakes = f"{wps['main']:.1f}/{wps['compositor']:.1f}/{wps['raw_mouse']:.1f}"
        pres = f"{row['presents_per_s']:.1f}"
        lines.append(
            f"{label:<22} {cpu:>6} {ws:>10} {priv:>10} {gpu:>22} "
            f"{thr:>4} {tmr:>14} {wakes:>18} {pres:>7}"
        )
    if report["contaminated"]:
        lines.append("* contaminated measurement")
    return "\n".join(lines) + "\n"


def run_benchmark(
    *,
    base_url: str,
    mcp_url: str,
    psk: str,
    seconds: float,
    settle_seconds: float,
    allow_busy: bool,
) -> tuple[dict[str, Any] | None, str | None, int]:
    """Execute the 4-row benchmark. Returns `(report, cleanup_error, exit_code)`."""
    status = admin_get_json(base_url, psk, "/admin/status?cpu=0")
    contaminated = preflight_status(status, allow_busy=allow_busy)

    session = DisposableMcpSession(mcp_url, psk)
    prev_sigint = signal.getsignal(signal.SIGINT)
    cleanup_error: str | None = None
    report: dict[str, Any] | None = None
    exit_code = 0

    def _on_sigint(_signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGINT, _on_sigint)
    try:
        rows: list[dict[str, Any]] = []

        # Row 1: dormant empty — sampled BEFORE opening any MCP scope so the HUD has
        # zero sessions, no fleet roster pill, and disarmed raw-mouse listening.
        if settle_seconds > 0:
            time.sleep(settle_seconds)
        rows.append(_sample_row(base_url, psk, ROW_NAMES[0], seconds, contaminated=contaminated))

        session.open()
        notif_zone, (dock_surface, dock_param, dock_lo, dock_hi, dock_is_int) = verify_permissions(session)
        ttl_ms = max(60_000, int((seconds + settle_seconds + 15.0) * 1000))
        mid_val: float | int = int(round((dock_lo + dock_hi) / 2)) if dock_is_int else (dock_lo + dock_hi) / 2.0

        # Row 2: dormant with content (unfocused card + dock widget + attached portal)
        _must_tool(
            session,
            "hud_publish",
            {
                "surface": notif_zone,
                "key": NOTIF_KEY,
                "content": {
                    "type": "notification",
                    "title": "Cost benchmark",
                    "body": "Unfocused dormant content row.",
                },
                "ttl_ms": ttl_ms,
            },
        )
        _must_tool(
            session,
            "hud_publish",
            {"surface": dock_surface, "params": {dock_param: mid_val}, "ttl_ms": ttl_ms},
        )
        _must_tool(
            session,
            "hud_publish",
            {
                "surface": f"portal:{PORTAL_ID}",
                "display_name": "Cost benchmark",
                "content": "Unfocused attached portal for dormant content row.\n",
                "ttl_ms": ttl_ms,
            },
        )
        if settle_seconds > 0:
            time.sleep(settle_seconds)
        rows.append(_sample_row(base_url, psk, ROW_NAMES[1], seconds, contaminated=contaminated))

        # Row 3: portal streaming
        _must_tool(session, "hud_clear", {"surface": notif_zone, "key": NOTIF_KEY})
        _must_tool(session, "hud_clear", {"surface": dock_surface})
        if settle_seconds > 0:
            time.sleep(settle_seconds)

        def _stream_portal(duration: float) -> None:
            deadline = time.monotonic() + duration
            step = 0
            while True:
                step += 1
                _must_tool(
                    session,
                    "hud_publish",
                    {
                        "surface": f"portal:{PORTAL_ID}",
                        "content": f"stream line {step}\n",
                        "ttl_ms": ttl_ms,
                    },
                )
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                time.sleep(min(0.1, remaining))

        rows.append(_sample_row(base_url, psk, ROW_NAMES[2], seconds, contaminated=contaminated, driver=_stream_portal))

        # Row 4: widget animating
        _must_tool(session, "hud_clear", {"surface": f"portal:{PORTAL_ID}"})
        start_val: float | int = int(round(dock_lo)) if dock_is_int else dock_lo
        _must_tool(
            session,
            "hud_publish",
            {"surface": dock_surface, "params": {dock_param: start_val}, "ttl_ms": ttl_ms},
        )
        if settle_seconds > 0:
            time.sleep(settle_seconds)

        def _animate_widget(duration: float) -> None:
            deadline = time.monotonic() + duration
            step = 0
            span = dock_hi - dock_lo
            while True:
                step += 1
                frac = (step % 20) / 20.0
                val: float | int = int(round(dock_lo + span * frac)) if dock_is_int else round(dock_lo + span * frac, 3)
                _must_tool(
                    session,
                    "hud_publish",
                    {"surface": dock_surface, "params": {dock_param: val}, "ttl_ms": ttl_ms},
                )
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                time.sleep(min(0.05, remaining))

        rows.append(_sample_row(base_url, psk, ROW_NAMES[3], seconds, contaminated=contaminated, driver=_animate_widget))

        report = {
            "contaminated": contaminated,
            "seconds_per_row": seconds,
            "surfaces": {"notification": notif_zone, "dock": dock_surface, "portal": f"portal:{PORTAL_ID}"},
            "rows": rows,
        }
    except KeyboardInterrupt:
        print("hud_cost_bench: interrupted (SIGINT); cleaning up benchmark session...", file=sys.stderr)
        exit_code = 130
    except BenchError as err:
        print(f"hud_cost_bench: {err}", file=sys.stderr)
        exit_code = err.exit_code
    finally:
        # Ignore SIGINT briefly while attempting mandatory DELETE /mcp cleanup.
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            cleanup_error = session.close()
        finally:
            signal.signal(signal.SIGINT, prev_sigint)
        if cleanup_error is not None:
            print(f"hud_cost_bench: CLEANUP FAILED: {cleanup_error}", file=sys.stderr)
            if exit_code == 0:
                exit_code = 1

    return report, cleanup_error, exit_code


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run the 4-row HUD cost benchmark.")
    parser.add_argument("--host", help="HUD host (default: HUD_HOST)")
    parser.add_argument("--seconds", type=float, default=10.0, help="Sampling window per row in seconds")
    parser.add_argument("--settle-seconds", type=float, default=1.0, help="Settle pause before each row")
    parser.add_argument(
        "--allow-busy",
        action="store_true",
        help="Allow running with existing holdings/sessions (marks output contaminated; still refuses incomplete holdings)",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON output")
    args = parser.parse_args(argv)

    if not math.isfinite(args.seconds) or args.seconds <= 0:
        print("hud_cost_bench: --seconds must be a positive finite number", file=sys.stderr)
        return 2
    if not math.isfinite(args.settle_seconds) or args.settle_seconds < 0:
        print("hud_cost_bench: --settle-seconds must be a non-negative finite number", file=sys.stderr)
        return 2

    try:
        base_url = hud_env.base_url(args.host)
        psk = hud_env.load_psk(args.host)
    except hud_env.HudEnvError as err:
        print(f"hud_cost_bench: {err}", file=sys.stderr)
        return 2

    mcp_url = base_url + "/mcp"
    try:
        report, cleanup_error, exit_code = run_benchmark(
            base_url=base_url,
            mcp_url=mcp_url,
            psk=psk,
            seconds=args.seconds,
            settle_seconds=args.settle_seconds,
            allow_busy=args.allow_busy,
        )
    except BenchError as err:
        print(f"hud_cost_bench: {err}", file=sys.stderr)
        return err.exit_code

    if report is not None:
        if cleanup_error is not None:
            report["cleanup_error"] = cleanup_error
        if args.json:
            sys.stdout.write(json.dumps(report, indent=2) + "\n")
        else:
            sys.stdout.write(format_table(report))
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
