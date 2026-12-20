#!/usr/bin/env python3
"""Drive a real tze_hud with real OS input (T13 tiers L and W).

Tier L (`--injector xtest`, Linux): each run starts its own Xvfb and plays
scenarios through XTEST (`xdotool`). Tier W (`--injector sendinput`,
Windows): only on a GitHub-hosted VM, through Win32 `SendInput`
(`hud_sendinput.py`), as an informational step in `windows.yml`. Either way
the run starts its own HUD from `--exe` with a freshly seeded config, an
ephemeral loopback MCP port and gRPC disabled, and asserts on state:
the `/admin/status` surface blocks and MCP results. Pixels are checked only
inside rects that status reports. Readiness is observed (`idle_since_ms`),
never slept for, and nothing is retried.

Owned mode only. Input is injected only while `/admin/status` reports the
pid of the HUD this run launched, and only into the Xvfb this run started
(L) or while an owned process has the foreground window on a CI VM (W).

    just gesture                      # build, then every scenario
    just gesture composer unread      # selected scenarios
    just gesture restart              # Linux adapter kill and HUD restart survival table
    python3 scripts/ci/hud_gestures.py --exe target/debug/tze_hud [scenario...]

Artifacts land in `test_results/gestures/<sha>/<run>/` (gitignored): status
JSON and runtime screenshots before/after each scenario, an X screen grab and
the log tail on failure, and `timeline.json`. The Linux restart table measures
visibility and scoped ownership at reconnect, before republishing. A click
checks answer routing. Signed updates require a separate installed-build run.

Stdlib only (plus `xdotool`, `xmodmap`, `Xvfb` and optional `ffmpeg` for tier L).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import secrets
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_idle_efficiency import WAKEUP_CEILING, ZERO_GPU_CEILING  # noqa: E402
from windows_smoke import (  # noqa: E402  (sibling import; windows_smoke never imports this)
    RequestFailure,
    Smoke,
    capture_frame,
    encode_png_rgba,
    kill_pid,
    seed_config,
    wait_for_mcp,
    wait_until,
)

WINDOWS = sys.platform == "win32"
if WINDOWS:
    import hud_sendinput as WIN  # noqa: E402,N812  (ctypes Win32; imported only where it loads)
else:
    WIN = None

REPO = Path(__file__).resolve().parents[2]
CONFIG = REPO / "app/tze_hud_app/config/production.toml"
# Mesa llvmpipe ICD; older Mesa names it lvp_icd.x86_64.json (as in the justfile).
LAVAPIPE = next((p for p in (Path("/usr/share/vulkan/icd.d/lvp_icd.x86_64.json"),
                             Path("/usr/share/vulkan/icd.d/lvp_icd.json")) if p.exists()),
                Path("/usr/share/vulkan/icd.d/lvp_icd.json"))
SCREEN = (1280, 800)
DOCK_TOOLTIP_SCENARIO = "dock-countdown-tooltip"
DOCK_PROGRESS_SCENARIO = "dock-progress-hover"
DOCK_POPUP_RGB = (255, 208, 0)
DOCK_INK_RGB = (16, 24, 48)
# Canonical dock defaults (crates/tze_hud_config/src/tokens.rs,
# crates/tze_hud_scene/src/types.rs::ZoneRegistry::dock_aperture,
# crates/tze_hud_scene/src/dock.rs::DockLayout::new) and shipped 320x50 progress art.
DOCK_APERTURE_WIDTH_PCT = 0.35
DOCK_CAPTION_WIDTH_DP = 136
DOCK_GAP_DP = 8
DOCK_ROW_HEIGHT_DP = 52
DOCK_PROGRESS_ASPECT = 320 / 50
SETTLE_S = 5.0  # bound on any one observed transition
# A focused composer's caret blink presents about every 530 ms, so the HUD
# counts as settled once nothing has presented for this long (docs/api.md).
SETTLED_IDLE_MS = 300


class Refused(RuntimeError):
    """A guard refused to inject input or to run against something not owned."""


class ForeignForeground(Refused):
    """The Windows guard verified HUD identity, but foreground is unowned."""

    def __init__(self, pid: int) -> None:
        super().__init__(f"the foreground window belongs to pid {pid}, not an owned process")
        self.pid = pid


class PartialButtonBatch(Refused):
    """A native click may have left a button down. End input on this desktop."""


class ScenarioFailed(AssertionError):
    def __init__(self, step: str, last: object) -> None:
        super().__init__(step)
        self.step = step
        self.last = last


class LinkTargetLost(ScenarioFailed):
    """A link guard observed a changed physical target before native submission."""

    def __init__(self, phase: str, step: str, last: dict) -> None:
        super().__init__(step, last)
        self.phase = phase


# ── Guards ───────────────────────────────────────────────────────────────────


def check_owned(*, started_display: str | None, target_display: str | None,
                owned_pid: int | None, status_pid: object, url: str) -> None:
    """Refuse unless input would reach this run's Xvfb and this run's HUD."""
    host = urllib.parse.urlsplit(url).hostname
    if host not in {"127.0.0.1", "localhost", "::1"}:
        raise Refused(f"refusing a borrowed HUD URL (host {host!r}); this harness owns its HUD")
    if not started_display or target_display != started_display:
        raise Refused(f"DISPLAY {target_display!r} is not the Xvfb this run started ({started_display!r})")
    if owned_pid is None:
        raise Refused("no owned HUD process")
    if status_pid != owned_pid:
        raise Refused(f"/admin/status pid {status_pid!r} is not the owned HUD pid {owned_pid}")


def check_owned_windows(*, github_actions: str | None, foreground_pid: int, owned_hud_pid: int | None,
                        helper_pids: list[int], status_pid: object, url: str) -> None:
    """Refuse SendInput unless this is a CI VM and an owned process has the foreground."""
    check_windows_hud(github_actions=github_actions, owned_hud_pid=owned_hud_pid, status_pid=status_pid, url=url)
    if foreground_pid not in {owned_hud_pid, *helper_pids}:
        raise ForeignForeground(foreground_pid)


def check_windows_hud(*, github_actions: str | None, owned_hud_pid: int | None, status_pid: object, url: str) -> None:
    """Check the hosted HUD's identity before any foreground preparation."""
    host = urllib.parse.urlsplit(url).hostname
    if host not in {"127.0.0.1", "localhost", "::1"}:
        raise Refused(f"refusing a borrowed HUD URL (host {host!r}); this harness owns its HUD")
    if github_actions != "true":
        raise Refused("SendInput reaches the real desktop; it runs only on a CI VM (GITHUB_ACTIONS=true)")
    if owned_hud_pid is None:
        raise Refused("no owned HUD process")
    if status_pid != owned_hud_pid:
        raise Refused(f"/admin/status pid {status_pid!r} is not the owned HUD pid {owned_hud_pid}")


def cursor_at_link(cursor: list[int] | None, point: tuple[int, int]) -> bool:
    # Absolute SendInput normalization can round a physical pixel.
    return cursor is not None and all(abs(actual - wanted) <= 1 for actual, wanted in zip(cursor, point))


def foreign_link_point_details(owner: dict | None, pid: int | None) -> dict:
    if owner is None or owner["pid"] == pid:
        return {}
    try:
        details = WIN.window_owner_details(owner["hwnd"], owner["pid"])
    except OSError:
        return {}  # The native lookup is diagnostic only.
    return {"point_owner_details": details} if details else {}


# ── Geometry ─────────────────────────────────────────────────────────────────


def scene_ready(status: dict) -> bool:
    """One bounded scene read supplies all three arrays. Null means busy."""
    return all(isinstance(status.get(key), list) for key in ("portals", "notifications", "widgets"))


def portal_entry(status: dict, surface: str) -> dict | None:
    return next((p for p in status.get("portals") or [] if p.get("s") == surface), None)


def notification_entry(status: dict, key: str, surface: str = "zone:notification-area") -> dict | None:
    return next((p for p in status.get("notifications") or []
                 if p.get("s") == surface and p.get("key") == key), None)


FOREIGN_AGENT = "gesture-foreign"


def keyed_cards(status: dict, key: str) -> list[list[str]]:
    """Action labels of every drawn, non-exiting notification card with `key`.

    Status omits publishers and bodies, so cross-agent scenarios tell same-key
    cards apart by their distinct action labels."""
    return [[a["label"] for a in card.get("actions") or []]
            for card in status.get("notifications") or []
            if card.get("s") == "zone:notification-area" and card.get("key") == key
            and card.get("state") != "exiting"]


def widget_entry(status: dict, surface: str) -> dict | None:
    return next((p for p in status.get("widgets") or [] if p.get("s") == surface), None)


def resolve_target(status: dict, target: str) -> tuple[int, int]:
    """Centre of a reported portal pane, card control, or widget hover target.

    Card targets are `zone:<name>/<key>/<index|close|goto>`; widget targets are
    `widget:<instance>/hover`; pairing-card targets are `system-card/<code|mcp|close>`.
    No geometry is inferred from pixels or layout.
    """
    surface, _, pane = target.partition("/")
    if surface == "system-card":
        card = status.get("system_card") or {}
        rect = ((card.get("controls") or {}).get(pane) or {}).get("rect")
    elif surface.startswith("zone:"):
        key, sep, control = pane.rpartition("/")
        if not sep:
            key, control = pane, ""
        card = notification_entry(status, key, surface)
        if card is None:
            raise LookupError(f"{surface}/{key} is not on screen")
        if control in {"close", "goto"}:
            rect = card.get(control)
        elif control:
            try:
                index = int(control)
                if index < 0:
                    raise IndexError(index)
                rect = card["actions"][index]["rect"]
            except (KeyError, ValueError, IndexError):
                raise LookupError(f"{target} is not shown") from None
        else:
            rect = card["rect"]
    elif surface.startswith("widget:"):
        widget = widget_entry(status, surface)
        if widget is None:
            raise LookupError(f"{surface} is not on screen")
        rect = widget.get("hover_target") if pane == "hover" else widget["rect"]
    else:
        portal = portal_entry(status, surface)
        if portal is None:
            raise LookupError(f"{surface} is not on screen")
        rect = portal["rect"] if not pane else (portal.get("panes") or {}).get(pane)
    if not rect:
        raise LookupError(f"{target} is not shown")
    displays = status.get("displays") or []
    if displays and (displays[0].get("x"), displays[0].get("y")) != (0, 0):
        raise LookupError(f"primary display origin is {displays[0].get('x')},{displays[0].get('y')}, not 0,0")
    return round(rect["x"] + rect["w"] / 2), round(rect["y"] + rect["h"] / 2)


# ── Input ────────────────────────────────────────────────────────────────────


class XTest:
    """XTEST input through xdotool, only on the display this run started."""

    name = "xtest"

    def __init__(self, display: str, guard: Callable[[], None], authority: Path | None = None) -> None:
        self.display = display
        self.guard = guard
        self.authority = authority
        self.calls = 0
        self._unicode_keycodes: dict[str, int] = {}

    def _x11_env(self) -> tuple[dict[str, str], dict[str, object]]:
        env = dict(os.environ, DISPLAY=self.display)
        opts: dict[str, object] = {}
        if self.authority is not None:
            env["XAUTHORITY"] = str(self.authority)
            opts["timeout"] = 2
        return env, opts

    def _run(self, *args: object) -> None:
        self.guard()
        env, opts = self._x11_env()
        subprocess.run(["xdotool", *map(str, args)], env=env, check=True, capture_output=True, **opts)
        self.calls += 1  # logged, never an assertion

    def _xmodmap(self, *args: str, input_text: str | None = None) -> str:
        self.guard()
        env, opts = self._x11_env()
        if input_text is not None:
            opts["input"] = input_text
        proc = subprocess.run(
            ["xmodmap", *args], env=env, check=True, capture_output=True, text=True, **opts,
        )
        return proc.stdout

    def _unused_keycodes(self) -> list[int]:
        """Unmapped X11 keycodes (>8) on this private Xvfb, excluding our own."""
        used = set(self._unicode_keycodes.values())
        unused: list[int] = []
        for line in self._xmodmap("-pke").splitlines():
            match = re.fullmatch(r"\s*keycode\s+(\d+)\s*=(.*)", line)
            if not match:
                continue
            keycode = int(match.group(1))
            rhs = match.group(2).strip()
            if keycode > 8 and keycode not in used and (not rhs or all(tok == "NoSymbol" for tok in rhs.split())):
                unused.append(keycode)
        return unused

    def move_abs(self, x: int, y: int) -> None:
        self._run("mousemove", x, y)

    def button(self, down: bool, button: int = 1) -> None:
        self._run("mousedown" if down else "mouseup", button)

    def click(self, button: int = 1, repeat: int = 1) -> None:
        self._run("click", "--repeat", repeat, "--delay", 15 if repeat < 50 else 3, button)

    def key(self, chord: str) -> None:
        self._run("key", "--delay", 30, chord)

    def key_state(self, key: str, down: bool) -> None:
        sym = "Shift_L" if key.lower() == "shift" else key
        self._run("keydown" if down else "keyup", sym)

    def type(self, text: str) -> None:
        self._run("type", "--delay", 30, text)

    def type_unicode(self, text: str) -> None:
        """Type Unicode text without xdotool's racy single-keycode remap/clear.

        `xdotool type` otherwise reuses one scratch keycode (8) per unmapped
        character and clears it back to NoSymbol immediately after release.
        Under CPU load `winit` handles `XkbMapNotify` by querying the live
        keymap after that clear or overwrite, dropping or mis-decoding the
        character. Pre-mapping each distinct non-ASCII character onto its own
        unused keycode keeps the keymap stable through event delivery.
        """
        if not text:
            self.guard()
            return
        needed = list(dict.fromkeys(ch for ch in text if not ch.isascii() and ch not in self._unicode_keycodes))
        if needed:
            unused = self._unused_keycodes()
            if len(unused) < len(needed):
                raise RuntimeError(
                    f"not enough unused X11 keycodes on {self.display} for {len(needed)} "
                    f"new Unicode char(s); only {len(unused)} available"
                )
            assignments = list(zip(needed, unused))
            script = "".join(
                f"keycode {keycode} = U{ord(ch):04X} U{ord(ch):04X}\n"
                for ch, keycode in assignments
            )
            self._xmodmap("-", input_text=script)
            self._unicode_keycodes.update(assignments)
        self._run("type", "--delay", 30, "--", text)

    def restore_unicode_keymap(self) -> None:
        """Clear keycodes allocated by `type_unicode` after delivery has settled."""
        if not self._unicode_keycodes:
            return
        script = "".join(f"keycode {keycode} =\n" for keycode in self._unicode_keycodes.values())
        self._xmodmap("-", input_text=script)
        self._unicode_keycodes.clear()


# ── Owned processes ──────────────────────────────────────────────────────────


def start_xvfb(first: int = 90, last: int = 199, *,
               authority_dir: Path | None = None) -> tuple[subprocess.Popen, str]:
    """Start Xvfb on the first free display number; return it once it is ready.

    Xvfb's own `-displayfd` search fails where the socket directory is
    read-only (WSLg mounts /tmp/.X11-unix that way; the abstract socket still
    works), so numbers are tried here and Xvfb's lock file settles races
    between parallel runs. `-displayfd` still reports readiness.
    """
    for number in range(first, last + 1):
        if Path(f"/tmp/.X{number}-lock").exists():
            continue
        auth_args = []
        if authority_dir is not None:
            from hud_x11_capture import write_authority

            authority = authority_dir / f"Xauthority-{number}"
            write_authority(authority, number)
            auth_args = ["-auth", str(authority), "-noreset"]
        read_fd, write_fd = os.pipe()
        try:
            proc = subprocess.Popen(
                ["Xvfb", f":{number}", "-displayfd", str(write_fd), "-screen", "0",
                 f"{SCREEN[0]}x{SCREEN[1]}x24", "-nolisten", "tcp", *auth_args],
                pass_fds=(write_fd,), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        except OSError:
            os.close(read_fd)
            raise
        finally:
            os.close(write_fd)
        with os.fdopen(read_fd) as pipe:
            ready, _, _ = select.select([pipe], [], [], 15)
            reported = pipe.readline().strip() if ready else ""  # empty when Xvfb exits (display taken)
        if not ready:
            proc.kill()
        if reported == str(number):
            return proc, f":{number}"
        proc.wait()
    raise RuntimeError(f"no free X display in :{first}..:{last}")


def free_port() -> int:
    """A free loopback port for --mcp-port (port 0 there disables MCP)."""
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def private_x11_geometry(output: str, window: str) -> tuple[int, int, int, int]:
    match = re.fullmatch(
        rf"WINDOW={re.escape(window)}\nX=(-?\d+)\nY=(-?\d+)\nWIDTH=([1-9]\d*)\nHEIGHT=([1-9]\d*)\nSCREEN=0\n?",
        output,
    )
    if not match:
        raise Refused("private HUD client geometry is unavailable")
    return tuple(map(int, match.groups()))


def pid_alive(pid: int) -> bool:
    if WINDOWS:  # os.kill(pid, 0) would terminate it there
        return WIN.process_alive(pid)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def windows_huds() -> list[int]:
    out = subprocess.run(["tasklist", "/FI", "IMAGENAME eq tze_hud.exe", "/FO", "CSV", "/NH"],
                         capture_output=True, text=True).stdout
    return [int(row.split('","')[1]) for row in out.splitlines() if row.startswith('"tze_hud.exe"')]


MOUSE_RECEIPT_LINE = re.compile(
    r"(?P<timestamp>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?Z) +DEBUG +"
    r"tze_hud_runtime::windowed: main thread: mouse input "
    r"state=(?P<state>Pressed|Released) button=(?P<button>Left|Right|Middle|Back|Forward|Other\(\d{1,5}\)) "
    r"secondary=(?P<secondary>None|Some\(\d{1,10}\)) "
    r"x=(?P<x>-?\d{1,20}(?:\.\d{1,20})?(?:[eE][+-]?\d{1,3})?) "
    r"y=(?P<y>-?\d{1,20}(?:\.\d{1,20})?(?:[eE][+-]?\d{1,3})?)"
)


@dataclass
class MouseReceiptCapture:
    """Optional existing-log evidence; never decides a gesture's result."""

    out: Path
    directory: Path | None = None
    evidence: dict = field(default_factory=lambda: {
        "filter": "info,tze_hud_runtime::windowed=debug",
        "identities": [], "errors": [], "absence_is_inconclusive": True,
    })

    def prepare(self, env: dict, exe: Path) -> None:
        try:
            self.evidence["clock_anchor"] = {"unix_s": time.time(), "monotonic_s": time.monotonic()}
            self.evidence["source_sha"] = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=REPO, capture_output=True, text=True,
                check=True, timeout=5).stdout.strip()
            with exe.open("rb") as binary:
                self.evidence["exe_sha256"] = hashlib.file_digest(binary, "sha256").hexdigest()
            self.evidence["exe"] = str(exe)
            directory = Path(tempfile.mkdtemp(prefix="hud_mouse_receipts_"))
            if directory.resolve().is_relative_to(self.out.resolve()):
                shutil.rmtree(directory)
                raise ValueError("raw log scratch must be outside the artifact tree")
            self.directory = directory
            env.update(TZE_HUD_LOG_DIR=str(self.directory), TZE_HUD_FILE_LOG=self.evidence["filter"])
        except Exception as err:  # Optional evidence must not change the input run's result.
            self.evidence["errors"].append(f"prepare: {type(err).__name__}: {err}")

    def observe(self, status: dict, owned_pid: int | None) -> None:
        # Called after startup or predecessor exit, using status already fetched by the harness.
        self.evidence["identities"].append({
            "owned_pid": owned_pid, "status_pid": status.get("pid"), "sha": status.get("sha"),
            "matches": (owned_pid is not None and status.get("pid") == owned_pid
                        and bool(self.evidence.get("source_sha"))
                        and status.get("sha") == self.evidence.get("source_sha")),
            "unix_s": time.time(), "monotonic_s": time.monotonic(),
        })

    def end_interval(self) -> None:
        if self.evidence["identities"] and "until" not in self.evidence["identities"][-1]:
            self.evidence["identities"][-1]["until"] = {
                "unix_s": time.time(), "monotonic_s": time.monotonic(),
            }

    def finish(self, owned_pids: list[int], survivors: list[str]) -> dict:
        evidence = self.evidence
        evidence.update(owned_pids=list(owned_pids), files=[], source_files=[], mouse_records=0,
                        unparsed_mouse_records=0, projection_truncated=False, logger_started=False,
                        pid_attribution="identity intervals exclude restart overlap; shared log lines have no PID")
        try:
            records = []
            if self.directory:
                for name in ("tze_hud.log.1", "tze_hud.log"):
                    path = self.directory / name
                    if not path.exists():
                        continue
                    # The existing logger rotates at 10 MiB, retaining one predecessor.
                    # Limit the read itself too, even if a surviving writer grows it.
                    with path.open("rb") as raw:
                        data = raw.read(12 * 1024 * 1024 + 1)
                    if len(data) > 12 * 1024 * 1024:
                        raise ValueError(f"{name} exceeds bounded log inspection")
                    evidence["source_files"].append({"name": name, "bytes": len(data),
                                                     "sha256": hashlib.sha256(data).hexdigest(),
                                                     "mouse_records": data.count(b"main thread: mouse input")})
                    evidence["mouse_records"] += data.count(b"main thread: mouse input")
                    evidence["logger_started"] |= b"log file path=" in data
                    for number, line in enumerate(data.decode("utf-8", errors="replace").splitlines(), 1):
                        if "main thread: mouse input" not in line:
                            continue
                        match = MOUSE_RECEIPT_LINE.fullmatch(line)
                        if not match:
                            evidence["unparsed_mouse_records"] += 1
                        elif len(records) < 10_000:
                            records.append(dict(match.groupdict(), source_file=name, source_line=number))
                        else:
                            evidence["projection_truncated"] = True
                evidence["rotated"] = (self.directory / "tze_hud.log.1").exists()
                # Publish only validated fields, never raw INFO, diagnostics or rejected files.
                if evidence["source_files"]:
                    data = "".join(json.dumps(record) + "\n" for record in records).encode("utf-8")
                    projection = self.out / "mouse-receipts.jsonl"
                    projection.write_bytes(data)
                    evidence["files"].append({"name": projection.name, "bytes": len(data),
                                              "sha256": hashlib.sha256(data).hexdigest()})
            evidence["projected_mouse_records"] = len(records)
        except Exception as err:  # Preserve the original gesture outcome even on artifact failure.
            evidence["errors"].append(f"capture: {type(err).__name__}: {err}")
        finally:
            if self.directory and not survivors:
                try:
                    shutil.rmtree(self.directory)
                    evidence["raw_cleanup"] = "removed"
                except OSError as err:
                    evidence["errors"].append(f"cleanup: {type(err).__name__}: {err}")
            elif self.directory:
                evidence["raw_cleanup"] = "deferred until surviving owned processes exit; outside artifact tree"
        try:
            identity_ok = bool(evidence["identities"]) and all(i["matches"] for i in evidence["identities"])
            if not evidence["files"]:
                evidence["capture_status"] = "unavailable"
            elif (evidence["errors"] or not identity_ok or survivors or not evidence["logger_started"]
                  or evidence.get("rotated") or len(owned_pids) > 1 or evidence["unparsed_mouse_records"]
                  or evidence["projection_truncated"]):
                evidence["capture_status"] = "partial"
            else:
                evidence["capture_status"] = "captured"
            # This is capture health, never a verdict that a missing mouse edge was not delivered.
            (self.out / "mouse-receipts.json").write_text(json.dumps(evidence, indent=1), encoding="utf-8")
        except Exception as err:  # The timeline still receives status if the separate receipt cannot be written.
            evidence["errors"].append(f"receipt: {type(err).__name__}: {err}")
            evidence["capture_status"] = "partial" if evidence["files"] else "unavailable"
        return evidence


PRODUCTION_DOCK = '[dock]\naccepts = ["progress-bar", "countdown"]\n'


def _replace_production_dock(config: str, dock_table: str, witness: str) -> str:
    if config.count(PRODUCTION_DOCK) != 1 or len(re.findall(r"^\s*\[dock\]", config, re.M)) != 1:
        raise Refused(f"unexpected source configuration for the {witness} witness")
    return config.replace(PRODUCTION_DOCK, dock_table, 1)


def dock_tooltip_config(config: str) -> str:
    """Set distinct pixel colors and narrow the dock in this scratch copy."""
    marker = "[design_tokens]\n"
    if config.count(marker) != 1:
        raise Refused("unexpected source configuration for the dock witness")
    tokens = ('"color.surface.container.high" = "#FFD000"\n'
              '"color.on_surface" = "#101830"\n'
              '"opacity.surface" = "1"\n')
    narrowed = _replace_production_dock(config, '[dock]\naccepts = ["countdown"]\nmax_rows = 2\n', "dock")
    return narrowed.replace(marker, marker + tokens, 1)


def dock_progress_config(config: str) -> str:
    """Narrow the dock and leave the shipped theme and artwork intact."""
    stock_theme = '[design_tokens]\ntheme = "tonal-glass"\n'
    if config.count(stock_theme) != 1:
        raise Refused("unexpected source configuration for the progress witness")
    return _replace_production_dock(config, '[dock]\naccepts = ["progress-bar"]\nmax_rows = 2\n', "progress")


@dataclass
class Run:
    exe: Path
    out: Path
    display: str = ""
    port: int = 0
    psk: str = field(default_factory=lambda: secrets.token_hex(16))
    # A second authenticated agent, for cross-agent isolation scenarios only.
    foreign_psk: str = field(default_factory=lambda: secrets.token_hex(16))
    foreign: Smoke | None = None
    xvfb: subprocess.Popen | None = None
    hud: subprocess.Popen | None = None
    owned_pids: list[int] = field(default_factory=list)
    home: Path | None = None
    config_dir: Path | None = None
    config: Path | None = None
    log: Path | None = None
    smoke: Smoke | None = None
    injector: str = "xtest"
    window_mode: str = "fullscreen"
    go_to_probe: bool = False
    roster_probe: bool = False
    inj: object | None = None  # XTest or hud_sendinput.SendInput
    helper_pids: list[int] = field(default_factory=list)  # owned non-HUD apps (scenario 10's Notepad)
    timeline: list[dict] = field(default_factory=list)
    publications: set[tuple[str, str | None]] = field(default_factory=set)
    grpc_port: int = field(default=0, init=False)
    mouse_receipts: MouseReceiptCapture | None = None
    dock_build_sha: str | None = None
    dock_scenario: str = DOCK_TOOLTIP_SCENARIO
    xauthority: Path | None = field(default=None, init=False)

    @property
    def pid(self) -> int | None:
        return self.owned_pids[-1] if self.owned_pids else None

    # Lifecycle ───────────────────────────────────────────────────────────

    def start(self, *, resident_raster: bool = False) -> None:
        if self.dock_build_sha:
            if self.injector == "sendinput":
                if (not WINDOWS or self.dock_scenario != DOCK_PROGRESS_SCENARIO
                        or self.window_mode != "fullscreen" or resident_raster
                        or os.environ.get("GITHUB_ACTIONS") != "true"
                        or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted"):
                    raise Refused("Windows dock progress needs private fullscreen SendInput on a GitHub-hosted VM")
            elif (sys.platform != "linux" or self.injector != "xtest" or self.window_mode != "fullscreen"
                  or resident_raster or not LAVAPIPE.is_file()):
                raise Refused("dock witness needs Linux, private fullscreen XTEST and llvmpipe")
        if self.injector == "sendinput":
            if os.environ.get("GITHUB_ACTIONS") != "true":
                raise Refused("tier W drives the real desktop; it runs only on a CI VM (GITHUB_ACTIONS=true)")
            running = windows_huds()
            if running:  # it would hold the chords and the port handover; never touch it
                raise Refused(f"tze_hud.exe is already running (pid {running}); this harness owns its HUD")
        self.home = Path(tempfile.mkdtemp(prefix="hud_gestures_home_"))
        if self.injector == "xtest":
            if self.dock_build_sha:
                self.xvfb, self.display = start_xvfb(authority_dir=self.home)
                self.xauthority = self.home / f"Xauthority-{self.display[1:]}"
            else:
                self.xvfb, self.display = start_xvfb()
            (self.home / ".config").mkdir()
            env = dict(os.environ, DISPLAY=self.display, WAYLAND_DISPLAY="", HOME=str(self.home),
                       XDG_CONFIG_HOME=str(self.home / ".config"))
            if LAVAPIPE.exists():
                env["VK_ICD_FILENAMES"] = str(LAVAPIPE)
            if self.xauthority:
                env.update(XAUTHORITY=str(self.xauthority), VK_DRIVER_FILES=str(LAVAPIPE),
                           WINIT_X11_SCALE_FACTOR="1", TZE_HUD_LOG_DIR=str(self.home))
                for key in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "TZE_HUD_FILE_LOG"):
                    env.pop(key, None)
        else:
            for name in ("LocalAppData", "AppData"):
                (self.home / name).mkdir()
            env = dict(os.environ, LOCALAPPDATA=str(self.home / "LocalAppData"), APPDATA=str(self.home / "AppData"))
        for key in ("GH_TOKEN", "GITHUB_TOKEN"):
            env.pop(key, None)
        env["TZE_HUD_LOG"] = "info"
        env["TZE_HUD_LOG_JSON"] = "1"
        if resident_raster:
            # Only the raster witness needs both listeners. Keep the first
            # reservation until the second is chosen so they cannot coincide.
            with socket.socket() as reservation:
                reservation.bind(("127.0.0.1", 0))
                self.grpc_port = reservation.getsockname()[1]
                self.port = free_port()
        else:
            self.grpc_port = 0
            self.port = free_port()
        config = seed_config(CONFIG, self.psk)
        self.config_dir = config.parent
        if self.dock_build_sha:
            configure = dock_progress_config if self.dock_scenario == DOCK_PROGRESS_SCENARIO else dock_tooltip_config
            config.write_text(configure(config.read_text(encoding="utf-8")), encoding="utf-8")
        elif self.roster_probe:
            config.write_text(
                _replace_production_dock(
                    config.read_text(encoding="utf-8"),
                    '[dock]\naccepts = ["progress-bar", "countdown"]\nroster = "expanded"\n',
                    "dock-roster",
                ),
                encoding="utf-8",
            )
        if self.go_to_probe:
            seeded = config.read_text(encoding="utf-8")
            config.write_text(seeded.replace("[runtime]\n",
                                             '[runtime]\ngo_to_apps = ["notepad.exe"]\n', 1),
                              encoding="utf-8")
        # Seed the second agent beside the first: PSK hash only, no admin grant.
        digest = hashlib.sha256(self.foreign_psk.encode()).hexdigest()
        with open(config.parent / "agents.toml", "a", encoding="utf-8") as agents:
            agents.write(f'\n[agents.{FOREIGN_AGENT}]\npsk_sha256 = "{digest}"\nallow = ["*"]\n')
        self.config = config
        self.log = (self.home if self.dock_build_sha else self.out) / "hud.log"
        dimensions = (["--width", str(SCREEN[0]), "--height", str(SCREEN[1])]
                      if self.window_mode == "fullscreen" else [])
        if self.mouse_receipts:
            self.mouse_receipts.prepare(env, self.exe)
        with open(self.log, "wb") as log:
            self.hud = subprocess.Popen(
                [str(self.exe), "--config", str(config), "--window-mode", self.window_mode,
                 *dimensions, "--grpc-port", str(self.grpc_port), "--mcp-port", str(self.port)],
                # Run from the scratch HOME for hygiene: nothing the HUD writes lands in the repo.
                env=env, cwd=self.home, stdout=log, stderr=subprocess.STDOUT,
            )
        self.owned_pids.append(self.hud.pid)
        self.smoke = Smoke(f"http://127.0.0.1:{self.port}/mcp", self.psk)
        self.foreign = Smoke(f"http://127.0.0.1:{self.port}/mcp", self.foreign_psk)
        wait_for_mcp(self.smoke, self.hud, 60)
        if resident_raster:
            # Capture uses the compositor's own frame and never injects input.
            if (self.hud.poll() is not None or self.status().get("pid") != self.pid
                    or (self.injector == "xtest" and (not self.xvfb or self.xvfb.poll() is not None))):
                raise Refused("raster witness did not reach its owned HUD and display")
            return
        self.inj = (XTest(self.display, self.guard, self.xauthority) if self.injector == "xtest"
                    else WIN.SendInput(self.guard))
        if self.injector == "sendinput":
            self._check_identity_mapping()
        if self.window_mode == "fullscreen":
            self.guard()
            if self.dock_build_sha and self.injector == "xtest":
                self.fit_private_dock_client()
        else:
            # An overlay may start without activation. No input is sent until
            # scenario 11 foregrounds its owned helper and the normal guard passes.
            if self.status().get("pid") != self.pid:
                raise Refused("overlay status is not the owned HUD")

    def fit_private_dock_client(self) -> None:
        """Apply borderless fullscreen client geometry on our bare Xvfb root."""
        from hud_x11_capture import Capture, CaptureError

        if self.xvfb is None or self.xauthority is None or self.pid is None:
            raise Refused("private HUD window setup requires Xvfb ownership")
        self.guard()
        env = {"DISPLAY": self.display, "XAUTHORITY": str(self.xauthority),
               "HOME": str(self.xauthority.parent), "PATH": os.defpath}

        def xdo(*args: str) -> str:
            self.guard()
            try:
                return subprocess.run(["xdotool", *args], env=env, check=True, capture_output=True,
                                      text=True, timeout=2).stdout
            except (OSError, subprocess.SubprocessError, UnicodeError):
                raise Refused("could not configure the owned X11 HUD client") from None

        try:
            capture = Capture(self.xvfb, self.display, self.xauthority, configure=True)
        except (CaptureError, OSError, EOFError, TimeoutError):
            raise Refused("could not verify the private X11 root for window setup") from None
        expected = (0, 0, *SCREEN)
        try:
            window = xdo("search", "--onlyvisible", "--pid", str(self.pid)).strip()
            if not re.fullmatch(r"[1-9]\d{0,9}", window):
                raise Refused("expected one visible X11 window for the owned HUD")

            def client_geometry():
                return private_x11_geometry(xdo("getwindowgeometry", "--shell", window), window)

            geometry = client_geometry()
            if geometry[2:] != SCREEN:
                # Bare Xvfb has no WM to honor winit's borderless fullscreen
                # request. Resize the actual window before notifying the client.
                xdo("windowsize", "--sync", window, *map(str, SCREEN))
            # Real moves invalidate winit's cached root-relative position. A
            # verified synthetic ConfigureNotify then supplies the WM position.
            if geometry[:2] != (1, 1):
                xdo("windowmove", "--sync", window, "1", "1")
            xdo("windowmove", "--sync", window, "0", "0")
            if client_geometry() != expected:
                raise Refused("actual private HUD client does not fill the owned root")
            capture.publish_client_geometry(int(window), self.pid)
        finally:
            if capture.close() != {"returncode": 0, "forced": False, "reaped": True}:
                raise Refused("private X11 window setup probe did not exit cleanly")

        def reported(status):
            displays = status.get("displays") or []
            return (status.get("pid") == self.pid and status.get("sha") == self.dock_build_sha
                    and len(displays) == 1 and displays[0].get("primary") is True
                    and tuple(displays[0].get(k) for k in ("x", "y", "width", "height")) == expected)

        self.expect("owned fullscreen client and reported display fill the private X11 root", reported)

    def _check_identity_mapping(self) -> None:
        """Status rects are scene pixels; SendInput takes physical ones. Run only where they agree."""
        def reported():
            displays = self.status().get("displays") or []
            return bool(displays and displays[0].get("width")), displays
        try:
            displays, _ = wait_until(reported, what="displays reported", timeout_s=30, interval_s=0.2)
        except AssertionError:
            raise Refused("/admin/status never reported the primary display") from None
        primary = displays[0]
        physical = WIN.screen_size()
        scene = (primary.get("width"), primary.get("height"))
        if WIN.system_dpi() != 96 or scene != physical or (primary.get("x"), primary.get("y")) != (0, 0):
            raise Refused(f"scene-to-screen mapping is not identity (scene {scene}, screen {physical}, "
                          f"dpi {WIN.system_dpi()}); add a scaled mapping before running here")

    def guard(self) -> None:
        if self.injector == "sendinput":
            status = self.status()
            check_owned_windows(github_actions=os.environ.get("GITHUB_ACTIONS"),
                                foreground_pid=WIN.foreground_pid(),
                                owned_hud_pid=self.pid if self.pid and pid_alive(self.pid) else None,
                                helper_pids=[p for p in self.helper_pids if pid_alive(p)],
                                status_pid=status.get("pid"), url=self.smoke.url)
            return
        if not self.xvfb or self.xvfb.poll() is not None:
            raise Refused("the harness's Xvfb is gone; its display number may be reused")
        status = self.status()
        check_owned(started_display=self.display, target_display=self.inj.display if self.inj else self.display,
                    owned_pid=self.pid if self.pid and pid_alive(self.pid) else None,
                    status_pid=status.get("pid"), url=self.smoke.url)

    def stop(self) -> list[str]:
        """Terminate everything this run started; return what survived."""
        survivors = []
        windows_dock = self.dock_build_sha and self.injector == "sendinput"
        if self.hud and self.hud.poll() is None:
            self.hud.terminate()
            try:
                self.hud.wait(15)
            except subprocess.TimeoutExpired:
                self.hud.kill()
                if windows_dock:
                    try:
                        self.hud.wait(2)
                    except subprocess.TimeoutExpired:
                        pass
        tracked = [] if windows_dock else self.owned_pids + self.helper_pids
        for pid in tracked:
            if pid_alive(pid):
                kill_pid(pid)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and any(pid_alive(p) for p in tracked):
            time.sleep(0.1)
        if self.hud:
            self.hud.poll()  # reap our direct child
        if windows_dock:
            if self.hud and self.hud.poll() is None:
                survivors.append("owned Windows dock HUD")
        else:
            survivors += [f"hud pid {p}" for p in self.owned_pids if pid_alive(p) and not self._zombie(p)]
            survivors += [f"helper pid {p}" for p in self.helper_pids if pid_alive(p)]
        # A replacement HUD that never answered was never recorded; find it by
        # this run's private HOME, which nothing else uses.
        for pid in self._strays():
            if windows_dock:
                # This witness cannot restart the HUD. Its only process is the owned handle above.
                survivors.append("unexpected unowned HUD")
                break
            kill_pid(pid)
            survivors.append(f"unrecorded hud pid {pid}")
        if self.xvfb:
            self.xvfb.terminate()
            try:
                self.xvfb.wait(10)
            except subprocess.TimeoutExpired:
                self.xvfb.kill()
                if self.dock_build_sha:
                    try:
                        self.xvfb.wait(2)
                    except subprocess.TimeoutExpired:
                        survivors.append(f"Xvfb pid {self.xvfb.pid}")
                else:
                    survivors.append(f"Xvfb pid {self.xvfb.pid}")
        for path in (self.home, self.config_dir):
            if path:
                shutil.rmtree(path, ignore_errors=True)
        return survivors

    def _strays(self) -> list[int]:
        if self.hud is None:  # never launched: nothing here is ours
            return []
        if WINDOWS:  # start() refused unless none ran before, so any left now is this run's
            return [pid for pid in windows_huds() if pid not in self.owned_pids]
        if not self.home:
            return []
        marker = f"HOME={self.home}".encode() + b"\0"
        strays = []
        for proc in Path("/proc").iterdir():
            if not proc.name.isdigit() or int(proc.name) in self.owned_pids or int(proc.name) == os.getpid():
                continue
            try:
                if marker in (proc / "environ").read_bytes() and not self._zombie(int(proc.name)):
                    strays.append(int(proc.name))
            except OSError:
                continue
        return strays

    @staticmethod
    def _zombie(pid: int) -> bool:
        try:
            return Path(f"/proc/{pid}/stat").read_text().split()[2] == "Z"
        except OSError:
            return False

    # Observation ─────────────────────────────────────────────────────────

    def status(self) -> dict:
        return json.loads(self.smoke.get("/admin/status?cpu=0")[1])

    def cost_only(self) -> dict:
        return json.loads(self.smoke.get("/admin/status?cost_only=1")[1])

    def scene(self) -> dict:
        """Wait for geometry only when using it. Ownership guards read status directly."""
        status = self.status()
        return status if scene_ready(status) else self.expect("scene geometry available", scene_ready)

    def portal(self, surface: str) -> dict | None:
        return portal_entry(self.scene(), surface)

    def mark(self) -> None:
        """Remember the presented-frame count before an action that will render."""
        self._since = self.status().get("frames_presented") or 0

    def settle(self, timeout_s: float = SETTLE_S) -> dict:
        """Wait for a frame after the last action, then SETTLED_IDLE_MS of quiet.

        Requiring a fresh frame keeps idleness from before the action (its
        frame not yet presented) from passing as settled.
        """
        since = getattr(self, "_since", None)

        last: dict = {}

        def probe():
            nonlocal last
            last = self.status()
            fresh = since is None or (last.get("frames_presented") or 0) > since
            return fresh and scene_ready(last) and (last.get("idle_since_ms") or 0) >= SETTLED_IDLE_MS, None
        try:
            wait_until(probe, what="HUD settles", timeout_s=timeout_s, interval_s=0.05)
        except AssertionError:
            raise ScenarioFailed("settle", {k: last.get(k) for k in ("frames_presented", "idle_since_ms", "portals", "notifications", "widgets", "dock")}
                                 | {"frames_before_action": since}) from None
        status = last
        self._since = None
        return status

    def expect(self, what: str, check: Callable[[dict], bool], timeout_s: float = SETTLE_S,
               interval_s: float = 0.05) -> dict:
        """Wait for a status in which `check` holds; fail with the last one seen."""
        last: dict = {}

        def probe():
            nonlocal last
            last = self.status()
            try:
                return scene_ready(last) and bool(check(last)), last
            except (KeyError, TypeError, LookupError):
                return False, last
        try:
            wait_until(probe, what=what, timeout_s=timeout_s, interval_s=interval_s)
        except AssertionError:
            raise ScenarioFailed(what, {k: last.get(k) for k in ("portals", "notifications", "widgets", "dock", "link_launches", "window_activations", "idle_since_ms")}) from None
        self.step(f"ok {what}")
        return last

    def observe_for(self, what: str, check: Callable[[dict], bool], seconds: float) -> dict:
        """Require a state throughout a measured interval; status reads do not refresh portals.

        This observes a duration contract, rather than sleeping and assuming
        readiness. No publish, input poll, hold or injected event occurs here.
        """
        started = time.monotonic()
        deadline = started + seconds
        self.step(f"observe {what} for at least {seconds:.1f}s")
        while True:
            status = self.status()
            try:
                valid = scene_ready(status) and bool(check(status))
            except (KeyError, TypeError, LookupError):
                valid = False
            if not valid:
                raise ScenarioFailed(what, {"elapsed_s": round(time.monotonic() - started, 3),
                                            "safe_mode": status.get("safe_mode"), "portals": status.get("portals"),
                                            "notifications": status.get("notifications"), "widgets": status.get("widgets"),
                                            "link_launches": status.get("link_launches")})
            left = deadline - time.monotonic()
            if left <= 0:
                self.step(f"ok {what} throughout {time.monotonic() - started:.3f}s")
                return status
            time.sleep(min(left, 0.2))

    def step(self, what: str) -> None:
        self.timeline.append({"t": round(time.monotonic(), 3), "step": what})

    # Gestures ────────────────────────────────────────────────────────────

    def point(self, target: str) -> tuple[int, int]:
        self.mark()
        x, y = resolve_target(self.scene(), target)
        self.glide(x, y)
        self.step(f"point {target} {x},{y}")
        return x, y

    def expect_cursor(self, target: str, hand: bool) -> None:
        """Rest the pointer on a target; /admin/status `cursor` is the hand exactly when a press acts."""
        self.point(target)
        self.expect(f"{'hand' if hand else 'no hand'} over {target}",
                    lambda st: (st.get("cursor") == "hand") == hand)

    def click(self, target: str | None = None) -> None:
        if target:
            self.point(target)
        else:
            self.mark()
        self.inj.click()
        self.step(f"click {target or ''}".rstrip())

    def click_link(self, point: tuple[int, int], *, repeat: int = 1,
                   confirm: Callable[[], None] | None = None, hwnd: int | None = None,
                   deadline: float | None = None) -> None:
        """At a link, check the physical click target after the normal Windows guard."""
        if self.injector != "sendinput":
            self.inj.click(repeat=repeat)
            return

        def check_target() -> None:
            if confirm is not None:
                confirm()
            observed = WIN.click_target_snapshot()
            self.timeline.append({
                "t": round(time.monotonic(), 3),
                "step": "link click target before SendInput",
                "click_target_before_send": observed,
                "intended_point": list(point),
                "owned_hud_pid": self.pid,
                "repeat": repeat,
            })
            cursor = observed["cursor"]
            at_cursor = observed["at_cursor"]
            foreground = observed["foreground"]
            at_target = cursor_at_link(cursor, point)
            foreign_target = at_cursor is not None and at_cursor["pid"] != self.pid
            if deadline is not None and time.monotonic() >= deadline:
                raise ScenarioFailed("within the card link press deadline", {
                    "intended_point": list(point), "click_target_before_send": observed,
                })
            if (not at_target or at_cursor is None or foreign_target
                    or foreground is None or foreground["pid"] != self.pid
                    or (hwnd is not None and (at_cursor["hwnd"] != hwnd or foreground["hwnd"] != hwnd))):
                last = {"intended_point": list(point), "owned_hud_pid": self.pid, "click_target_before_send": observed}
                if hwnd is not None:
                    last["expected_hwnd"] = hwnd
                if at_target:
                    last.update(foreign_link_point_details(at_cursor, self.pid))
                raise LinkTargetLost("button cursor", "owned HUD at the link click target", last)

        self.inj.click(repeat=repeat, before_send=check_target)

    def wheel(self, target: str, notches: int) -> None:
        """Positive notches scroll toward the start (wheel up); returns once the HUD handled them."""
        self.point(target)
        surface, _, pane = target.partition("/")
        here = "composer" if pane in {"composer", "input"} else "none"
        self.expect(f"pointer on {target}", on(surface, lambda p: p["hover"] == here))
        self.inj.click(4 if notches > 0 else 5, repeat=abs(notches))
        self.step(f"wheel {target} {notches}")
        self.handled(target)

    def glide(self, x: int, y: int) -> None:
        """Arrive at x,y in one motion event.

        The runtime retains a pointer move that finds the scene lock busy and
        replays it when the lock frees (hud-65gpz), so one jump updates hover.
        A pointer already resting at x,y gets a one-pixel lead-in so the
        arrival still produces motion.
        """
        if getattr(self, "_glide_at", None) == (x, y):
            self.inj.move_abs(x - 1, y)
        self.inj.move_abs(x, y)
        self._glide_at = (x, y)

    def handled(self, target: str) -> None:
        """Prove queued input was handled: hover a pane whose hover state differs, and observe it.

        The HUD handles input in order, so seeing the hover change means every
        notch queued before the move was handled too (wheel() confirmed the
        opposite hover before injecting, so this is a change). Without this a long
        burst still draining (Windows hands wheel messages over a few per
        frame) swallows the next gesture.
        """
        surface, _, pane = target.partition("/")
        other, hover = ("output", "none") if pane in {"composer", "input"} else ("composer", "composer")
        x, y = resolve_target(self.scene(), f"{surface}/{other}")
        self.glide(x, y)
        self.expect(f"input to {target} handled", on(surface, lambda p: p["hover"] == hover))

    def drag(self, start: tuple[int, int], end: tuple[int, int], *, release: bool = True, steps: int = 8) -> None:
        self.mark()
        self.inj.move_abs(*start)
        self.inj.button(True)
        for i in range(1, steps + 1):
            self.inj.move_abs(start[0] + (end[0] - start[0]) * i // steps,
                                start[1] + (end[1] - start[1]) * i // steps)
        if release:
            self.inj.button(False)
        self.step(f"drag {start} -> {end}{'' if release else ' (held)'}")

    def shift_click(self, point: tuple[int, int]) -> None:
        self.mark()
        self.glide(*point)
        self.inj.key_state("shift", True)
        try:
            time.sleep(0.03)
            self.inj.click()
            time.sleep(0.03)
        finally:
            self.inj.key_state("shift", False)
        self.step(f"shift+click {point}")

    def type(self, text: str) -> None:
        self.mark()
        self.inj.type(text)
        self.step(f"type {len(text)} chars")

    def key(self, chord: str) -> None:
        self.mark()
        self.inj.key(chord)
        self.step(f"key {chord}")

    # MCP ─────────────────────────────────────────────────────────────────

    def publish(self, surface: str, **args) -> dict:
        self.mark()
        is_error, reply = self.smoke.call("hud_publish", {"surface": surface, **args})
        if is_error:  # the refusal's code and hint, never content
            raise ScenarioFailed(f"hud_publish {surface} refused", {"code": reply.get("code"), "hint": reply.get("hint")})
        if surface.startswith(("zone:", "widget:")):
            self.publications.add((surface, args.get("key")))
        self.step(f"publish {surface}")
        return reply

    def inputs(self, wait_ms: int = 0) -> list[dict]:
        """Take and ack queued hud_input items."""
        is_error, reply = self.smoke.call("hud_input", {"wait_ms": wait_ms, "max_items": 20}, timeout_s=10 + wait_ms / 1000)
        if is_error:
            raise ScenarioFailed("hud_input refused", {"code": reply.get("code"), "hint": reply.get("hint"), "wait_ms": wait_ms})
        items = reply.get("items") or []
        if items:
            self.smoke.ok("hud_input", {"ack": [i["id"] for i in items]})
        return items

    def take(self, count: int, timeout_s: float = SETTLE_S) -> list[dict]:
        """Take and ack replies until `count` arrived or `timeout_s` passed (one bound, no retry)."""
        deadline = time.monotonic() + timeout_s
        items: list[dict] = []
        while len(items) < count:
            left = deadline - time.monotonic()
            if left <= 0:
                break
            items += self.inputs(wait_ms=int(min(left, 2.0) * 1000))
        return items

    def clear_publications(self) -> list[dict]:
        """Release this run's publications and portals; return unhandled input."""
        stray = self.inputs()
        for entry in self.smoke.ok("hud_surfaces").get("surfaces", []):
            if entry.get("s", "").startswith("portal:") and entry.get("state") not in {None, "detached"}:
                self.smoke.call("hud_clear", {"surface": entry["s"]})
        for surface, key in sorted(self.publications, key=lambda p: (p[0], p[1] or "")):
            args = {"surface": surface}
            if key is not None:
                args["key"] = key
            self.smoke.ok("hud_clear", args)
        self.publications.clear()
        return stray

    # Evidence ────────────────────────────────────────────────────────────

    def snapshot(self, name: str) -> dict:
        status = self.status()
        (self.out / f"{name}.status.json").write_text(json.dumps(status, indent=1))
        try:
            status_code, ctype, png = self.smoke.get_bytes("/admin/screenshot")
            if status_code == 200 and ctype == "image/png":
                (self.out / f"{name}.png").write_bytes(png)
        except (AssertionError, RequestFailure):
            pass
        return status

    def screen_grab(self, name: str, *, frame: tuple[int, int, bytes] | None = None) -> None:
        """Save the whole desktop or a desktop sample already taken for an assertion."""
        if WINDOWS:
            capture = WIN.desktop_rgba() if frame is None else frame
            (self.out / f"{name}.desktop.png").write_bytes(encode_png_rgba(*capture))
        elif shutil.which("ffmpeg"):
            subprocess.run(
                ["ffmpeg", "-loglevel", "error", "-f", "x11grab", "-video_size", f"{SCREEN[0]}x{SCREEN[1]}",
                 "-i", self.display, "-frames:v", "1", "-y", str(self.out / f"{name}.x11.png")],
                capture_output=True,
            )

    def frame(self) -> tuple[int, int, bytes]:
        return capture_frame(self.smoke)[0]


def region(frame: tuple[int, int, bytes], rect: dict, inset: int = 2) -> list[bytes]:
    """RGBA rows of `rect` (scene pixels) inside a decoded frame."""
    width, height, rgba = frame
    x0, y0 = max(0, int(rect["x"]) + inset), max(0, int(rect["y"]) + inset)
    x1 = min(width, int(rect["x"] + rect["w"]) - inset)
    y1 = min(height, int(rect["y"] + rect["h"]) - inset)
    return [rgba[(y * width + x0) * 4:(y * width + x1) * 4] for y in range(y0, y1)]


# ── Scenarios ────────────────────────────────────────────────────────────────

LINES = 60


def lines(prefix: str, start: int, count: int, pad: int = 0) -> str:
    return "\n".join(f"{prefix}-{i:03d}" + (" " + "x" * pad if pad else "") for i in range(start, start + count))


def first_line(portal: dict) -> str | None:
    return portal["output"]["first_visible_line"]


def tail_line(prefix: str, index: int) -> Callable[[dict], bool]:
    return lambda p: (p["output"]["last_visible_line"] or "").startswith(f"{prefix}-{index:03d}")


def on(surface: str, check: Callable[[dict], bool]) -> Callable[[dict], bool]:
    return lambda status: check(portal_entry(status, surface))


def open_portal(run: Run, surface: str, prefix: str, count: int = LINES, *, ttl_ms: int | None = 0, **args) -> None:
    # None leaves the normal idle deadline intact; 0 deliberately holds forever.
    run.publish(surface, content=lines(prefix, 0, count), **({"ttl_ms": ttl_ms} if ttl_ms is not None else {}), **args)
    run.expect(f"{surface} shows its tail", on(surface, lambda p: p["output"]["at_tail"] and tail_line(prefix, count - 1)(p)))
    run.settle()


def scenario_output_anchor(run: Run) -> None:
    """1. OUTPUT keeps its visible line through appends and head-trim."""
    s = "portal:g-anchor"
    # Each publish stays under the 4 KiB a single unit renders; six of them
    # cross the 16 KiB retention bound.
    chunk = 120
    publish = lambda n: run.publish(  # noqa: E731
        s, content=("\n" if n else "") + lines("a", n * chunk, chunk, pad=20), ttl_ms=0)
    for n in range(4):
        publish(n)
    run.expect("tail shown", on(s, lambda p: p["output"]["at_tail"] and tail_line("a", 4 * chunk - 1)(p)))
    run.settle()
    run.wheel(f"{s}/output", 2)
    run.expect("scrolled back", on(s, lambda p: p["output"]["at_tail"] is False))
    run.settle()
    anchor = first_line(run.portal(s))
    if not anchor:
        raise ScenarioFailed("a visible line to anchor on", {"anchor": anchor})
    publish(4)
    run.expect("append keeps the visible line", on(s, lambda p: p["output"]["unread"] > 0 and first_line(p) == anchor))
    run.settle()
    publish(5)
    run.settle()
    run.expect("head-trim keeps the visible line", on(s, lambda p: first_line(p) == anchor))
    # Wheel up in handled bursts until a burst no longer moves the view: the top.
    top = None
    for _ in range(12):
        run.wheel(f"{s}/output", 100)
        now = first_line(portal_entry(run.settle(), s))
        if now == top:
            break
        top = now
    else:
        raise ScenarioFailed("the view reaches the top", {"first_visible_line": top})
    # The top must be where the 16 KiB retention bound puts it, within one
    # publish: not a-000 (nothing trimmed) and not mid-buffer (a dropped burst).
    line_bytes = len(lines("a", 0, 1, pad=20)) + 1
    retained = (6 * chunk - int(top.split()[0][2:])) * line_bytes if top and top.startswith("a-") else -1
    if not 16 * 1024 - chunk * line_bytes < retained <= 16 * 1024:
        raise ScenarioFailed("the head was trimmed to the retention bound", {"top": top, "retained_bytes": retained})
    run.step(f"ok head trimmed: top is {top.split()[0]}")


def scenario_independent_scroll(run: Run) -> None:
    """2. Both speakers share the transcript and the composer stays fixed."""
    s = "portal:g-panes"
    open_portal(run, s, "p", expects_reply=True)
    panes = run.portal(s)["panes"]
    run.click(f"{s}/composer")
    run.expect("composer focused", on(s, lambda p: p["focus"] == "composer"))
    for i in range(30):
        run.type(f"reply {i:02d}")
        run.key("Return")
        if i % 10 == 9:
            if [item.get("text") for item in run.take(10)] != [f"reply {j:02d}" for j in range(i - 9, i + 1)]:
                raise ScenarioFailed("ten replies reach hud_input in order", {"last_index": i})
    run.expect("the last local reply is visible in the transcript",
               on(s, lambda p: p["output"]["at_tail"] and "reply 29" in (p["output"]["last_visible_line"] or "")))
    run.publish(s, content="After reply 29", expects_reply=True)
    run.expect("agent output follows the local reply in the same transcript",
               on(s, lambda p: "After reply 29" in (p["output"]["last_visible_line"] or "")))
    run.settle()
    run.wheel(f"{s}/output", 3)
    run.expect("reading earlier messages", on(s, lambda p: p["output"]["at_tail"] is False))
    anchor = first_line(portal_entry(run.settle(), s))
    run.type("z")
    run.expect("typing keeps the reading position",
               on(s, lambda p: p["input"]["draft_chars"] == 1 and first_line(p) == anchor))
    run.key("Return")
    if [i.get("text") for i in run.take(1)] != ["z"]:
        raise ScenarioFailed("submit sends the draft", {})
    run.expect("composer and header stay fixed across replies",
               on(s, lambda p: p["input"]["draft_chars"] == 0 and p["panes"]["composer"] == panes["composer"]
                  and p["panes"]["header"] == panes["header"]))


def scenario_unread(run: Run) -> None:
    """3. Backscroll always offers Latest. Only new output shows an unread count."""
    s = "portal:g-unread"
    open_portal(run, s, "u")
    latest = on(s, lambda p: p["output"]["at_tail"] is False and p["output"]["unread"] == 0
                and p["panes"]["unread_badge"] is not None)
    read = on(s, lambda p: p["output"]["at_tail"] and p["output"]["unread"] == 0
              and p["panes"]["unread_badge"] is None)
    run.expect("nothing unread at the tail", read)
    run.wheel(f"{s}/output", 3)
    run.expect("Latest without unread output", latest)
    run.publish(s, content="\n" + lines("u", LINES, 5))
    run.expect("unread counted and badged",
               on(s, lambda p: p["output"]["unread"] > 0 and p["panes"]["unread_badge"] is not None))
    run.expect_cursor(f"{s}/unread_badge", hand=True)
    run.wheel(f"{s}/output", -60)
    run.expect("tail clears unread", read)
    run.wheel(f"{s}/output", 3)
    run.expect("backscroll over read output stays clear", latest)
    run.click(f"{s}/unread_badge")
    run.expect("Latest works without a count", read)


def scenario_jump_to_latest(run: Run) -> None:
    """4. The badge click and wheel-to-tail both reach the tail and clear unread."""
    s = "portal:g-jump"
    open_portal(run, s, "j")
    for n, finish in enumerate(("badge", "wheel")):
        run.wheel(f"{s}/output", 3)
        run.publish(s, content="\n" + lines("j", LINES + 3 * n, 3))
        run.expect(f"unread badge shown before {finish}",
                   on(s, lambda p: p["output"]["unread"] > 0 and p["panes"]["unread_badge"] is not None))
        run.settle()
        if finish == "badge":
            run.click(f"{s}/unread_badge")
        else:
            run.wheel(f"{s}/output", -60)
        run.expect(f"{finish} reaches the tail and clears unread",
                   on(s, lambda p: p["output"]["at_tail"] and p["output"]["unread"] == 0
                      and tail_line("j", LINES + 3 * n + 2)(p)))


def scenario_badge_opaque(run: Run) -> None:
    """5. The unread badge is opaque: text scrolling under it never shows through."""
    s = "portal:g-badge"
    open_portal(run, s, "b")
    run.wheel(f"{s}/output", 3)
    run.publish(s, content="\n" + lines("b", LINES, 4))
    run.expect("unread badge shown",
               on(s, lambda p: p["output"]["unread"] > 0 and p["panes"]["unread_badge"] is not None))
    status = run.settle()
    badge = portal_entry(status, s)["panes"]["unread_badge"]
    before = run.frame()
    run.wheel(f"{s}/output", 1)
    run.expect("text under the badge moved, badge kept",
               on(s, lambda p: p["panes"]["unread_badge"] == badge and first_line(p) != first_line(portal_entry(status, s))))
    run.settle()
    after = run.frame()
    changed = sum(a != b for a, b in zip(region(before, badge), region(after, badge)))
    if changed:
        raise ScenarioFailed("badge pixels stay identical while text scrolls beneath", {"changed_rows": changed, "badge": badge})
    output = portal_entry(status, s)["panes"]["output"]
    if region(before, output) == region(after, output):
        raise ScenarioFailed("OUTPUT pixels changed with the scroll (control)", {"output": output})
    run.step("ok badge rows identical across a scroll; OUTPUT rows changed")


def scenario_composer(run: Run) -> None:
    """6. Hover, click focus, local echo, exact submit, a second send, typing while output streams,
    and Escape keeping the draft for one exact send after refocus (hud-ohgc9.4)."""
    s = "portal:g-composer"
    open_portal(run, s, "c", count=10, expects_reply=True)
    run.point(f"{s}/composer")
    run.expect("hover feedback", on(s, lambda p: p["hover"] == "composer"))
    run.click()
    run.expect("click focuses the composer", on(s, lambda p: p["focus"] == "composer"))
    text = "hello gesture"
    run.type(text)
    # Local echo: the draft is there before any MCP round trip is made.
    run.expect("local echo", on(s, lambda p: p["input"]["draft_chars"] == len(text)))
    run.key("Return")
    items = run.take(1)
    if [i.get("text") for i in items] != [text]:
        raise ScenarioFailed("Enter submits the exact text", {"items": items})
    run.expect("submit empties the draft", on(s, lambda p: p["input"]["draft_chars"] == 0))
    run.type("second send")
    run.key("Return")
    items = run.take(1)
    if [i.get("text") for i in items] != ["second send"]:
        raise ScenarioFailed("a second send without re-clicking", {"items": items})
    run.type("abc")
    run.expect("draft typed", on(s, lambda p: p["input"]["draft_chars"] == 3))
    for n in range(3):
        run.publish(s, content=f"\nstreamed {n}")
    run.expect("draft survives streamed output",
               on(s, lambda p: p["focus"] == "composer" and p["input"]["draft_chars"] == 3
                  and (p["output"]["last_visible_line"] or "").startswith("streamed 2")))
    run.key("Escape")
    run.expect("one Escape leaves and keeps the draft",
               on(s, lambda p: p["focus"] == "none" and p["input"]["draft_chars"] == 3))
    if items := run.inputs():
        raise ScenarioFailed("Escape sends nothing", {"items": items})
    run.point(f"{s}/composer")
    run.click()
    run.expect("refocus restores the kept draft",
               on(s, lambda p: p["focus"] == "composer" and p["input"]["draft_chars"] == 3))
    run.key("Return")
    items = run.take(1)
    if [i.get("text") for i in items] != ["abc"]:
        raise ScenarioFailed("Enter sends the kept text once", {"items": items})


def scenario_drawer(run: Run) -> None:
    """Switch between live conversations without losing drafts or misrouting a reply."""
    a, b = "portal:g-first", "portal:g-second"
    open_portal(run, a, "a", count=3, expects_reply=True)
    run.click(f"{a}/composer")
    run.type("kept")
    kept = on(a, lambda p: p["input"]["draft_chars"] == 4)
    run.expect("first draft", kept)
    run.publish(b, content="```python\ndef test_fn() -> None:\n    if False:\n        return 'hello world'\n```",
                ttl_ms=0, expects_reply=True)
    run.settle()
    run.snapshot("drawer.tabs")
    h = run.portal(a)["panes"]["header"]
    run.glide(int(h["x"] + h["w"] * 0.58), int(h["y"] + h["h"] * 2.1))
    run.click()
    run.expect("second tab active", on(b, lambda p: p["focus"] == "composer"))
    run.snapshot("drawer.python")
    run.key("alt+i")
    run.type("reply")
    run.key("Return")
    items = run.take(1)
    if [(item.get("s"), item.get("text")) for item in items] != [(b, "reply")]:
        raise ScenarioFailed("second tab receives its own reply", {"items": items})
    run.key("ctrl+k")
    run.expect("first draft restored", kept)
    run.settle()
    run.glide(int(h["x"] + h["w"] - 3 * h["h"]), int(h["y"] + h["h"] * 2.1))
    run.click()
    run.expect("minimized to tab row", on(a, lambda p: p["rect"]["h"] < 5 * h["h"]))
    run.settle()
    run.snapshot("drawer.minimized")
    run.glide(int(h["x"] + h["w"] * 0.15), int(h["y"] + h["h"] * 2.1))
    run.click()
    run.expect("draft restored after minimize", kept)


def scenario_keyboard(run: Run) -> None:
    """7. Tab reaches the composer, Shift+Tab stays in the portal, Enter submits."""
    s = "portal:g-keys"
    open_portal(run, s, "k", count=10, expects_reply=True)
    run.expect("starts unfocused", on(s, lambda p: p["focus"] == "none"))
    run.key("Tab")
    run.expect("Tab focuses the composer", on(s, lambda p: p["focus"] == "composer"))
    run.key("shift+Tab")
    run.expect("Shift+Tab reaches the drawer controls", on(s, lambda p: p["focus"] == "tile"))
    run.type("k")
    run.expect("typing returns to the composer with the first character",
               on(s, lambda p: p["focus"] == "composer" and p["input"]["draft_chars"] == 1))
    run.type(" k")
    run.expect("Space types into the draft",
               on(s, lambda p: p["focus"] == "composer" and p["input"]["draft_chars"] == 3))
    run.key("Return")
    items = run.take(1)
    if [i.get("text") for i in items] != ["k k"]:
        raise ScenarioFailed("keyboard-only submit", {"items": items})


def open_card(run: Run, key: str, *, actions: list[dict] | None = None, park_pointer: bool = True) -> dict:
    """Publish through MCP, then wait for the actual drawn card, never its estimate.

    Parking avoids the temporary press guard for a card drawn under a resting
    pointer. Hosted card-link defers pointer input until it owns the link point.
    """
    if park_pointer:
        run.glide(1, 1)
    run.publish("zone:notification-area", key=key, ttl_ms=0,
                content={"body": "Owned gesture check", "actions": actions or [
                    {"label": "First", "callback_id": f"{key}-first"},
                    {"label": "Second", "callback_id": f"{key}-second"}]})
    run.expect(f"card {key} geometry", lambda s: bool(
        (card := notification_entry(s, key)) and card["state"] != "exiting"))
    # A completed fade need not produce one more frame. Last-frame diagnostics
    # may correctly retain "entering" after the runtime has become quiescent;
    # wait on actual presentation/idleness rather than inventing a new frame.
    status = run.settle()
    return notification_entry(status, key)


def take_card_answer(run: Run, key: str, action: str, *, dismiss: bool = False,
                     reply_text: str | None = None) -> None:
    """One retained answer, its local exit, and no duplicate item."""
    items = run.take(1)
    if len(items) != 1 or items[0].get("action") != action or items[0].get("key") != key \
            or items[0].get("s") != "zone:notification-area" \
            or (dismiss and items[0].get("kind") != "dismiss") \
            or (reply_text is not None and items[0].get("text") != reply_text):
        raise ScenarioFailed(f"card {key} delivers one {action}", {"items": items, "status": run.status()})
    run.expect(f"card {key} exited", lambda s: notification_entry(s, key) is None)
    extra = run.inputs()
    if extra:
        raise ScenarioFailed(f"card {key} produced duplicate input", {"items": extra, "status": run.status()})


def scenario_card_click(run: Run) -> None:
    """R14.2 S1: a real action click returns one callback and the card exits."""
    key = "gesture-card-click"
    rect = open_card(run, key)["rect"]
    card = f"zone:notification-area/{key}"
    run.expect_cursor(f"{card}/close", hand=True)
    run.expect_cursor(f"{card}/0", hand=True)
    run.glide(int(rect["x"]) + 6, int(rect["y"]) + 6)  # the card's text corner presses nothing
    run.expect("no hand over card text", lambda st: st.get("cursor") != "hand")
    run.click(f"{card}/0")
    take_card_answer(run, key, f"{key}-first")


def foreign_call(run: Run, tool: str, args: dict) -> dict:
    run.mark()
    is_error, reply = run.foreign.call(tool, args)
    run.step(f"{FOREIGN_AGENT} {tool} {args.get('surface')} key={args.get('key')}")
    if is_error:
        raise ScenarioFailed(f"{FOREIGN_AGENT} {tool} refused", {"code": reply.get("code"), "hint": reply.get("hint")})
    return reply


def foreign_inputs(run: Run) -> list[dict]:
    is_error, reply = run.foreign.call("hud_input", {"max_items": 20})
    if is_error:
        raise ScenarioFailed(f"{FOREIGN_AGENT} hud_input refused", {"code": reply.get("code")})
    return reply.get("items") or []


def scenario_foreign_publisher(run: Run) -> None:
    """hud-bz9bv.6 AC10: another authenticated agent's same-key replace and
    keyed or whole clear never touch A's card, and A's answer routes only to A."""
    key, zone = "gesture-foreign", "zone:notification-area"
    # Both cards must fit the zone on the smallest harness display (tier L's
    # Xvfb reported 800x600, a 180 px zone), or the stack's visibility bound
    # hides one, which is not a replace: A's card has one action and the
    # foreign card none. Cards are told apart by action labels.
    mine, theirs = ["First"], []
    open_card(run, key, actions=[{"label": "First", "callback_id": f"{key}-first"}])
    foreign = {"surface": zone, "key": key, "ttl_ms": 0, "content": {"body": "Foreign gesture check"}}
    try:
        foreign_call(run, "hud_publish", foreign)
        run.expect("a foreign same-key publish adds its own card beside A's",
                   lambda st: sorted(keyed_cards(st, key)) == sorted([mine, theirs]))
        foreign_call(run, "hud_publish", foreign)  # the foreign agent's own same-key replace
        run.expect("a foreign same-key replace replaces only its own card",
                   lambda st: sorted(keyed_cards(st, key)) == sorted([mine, theirs]))
        foreign_call(run, "hud_clear", {"surface": zone, "key": key})
        run.expect("a foreign keyed clear removes only its own card", lambda st: keyed_cards(st, key) == [mine])
        foreign_call(run, "hud_publish", foreign)
        run.expect("foreign card back", lambda st: sorted(keyed_cards(st, key)) == sorted([mine, theirs]))
        foreign_call(run, "hud_clear", {"surface": zone})
        run.expect("a foreign whole-zone clear removes only its own cards", lambda st: keyed_cards(st, key) == [mine])
        run.observe_for("and A's card stays, unanswered", lambda st: keyed_cards(st, key) == [mine]
                        and all(c.get("chosen") is None for c in st.get("notifications") or []
                                if c.get("key") == key and c.get("state") != "exiting"), 0.3)
    finally:
        run.foreign.call("hud_clear", {"surface": zone})
    run.click(f"{zone}/{key}/0")
    take_card_answer(run, key, f"{key}-first")
    if items := foreign_inputs(run):
        raise ScenarioFailed("A's answer reaches no other agent", {"items": items})


class SessionSmoke(Smoke):
    """A Smoke that keeps the `Mcp-Session-Id` its `initialize` was issued,
    as the stdio adapter does: one Claude session on a shared pairing."""

    def __init__(self, url: str, psk: str, label: str) -> None:
        super().__init__(url, psk)
        self.session: str | None = None
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "_meta": {"tze-hud/label": label}})
        if not self.session:
            raise ScenarioFailed("initialize issues Mcp-Session-Id", {"label": label})

    def _open(self, request, timeout_s: float):
        if self.session:
            request.add_header("Mcp-Session-Id", self.session)
        resp = super()._open(request, timeout_s)
        self.session = self.session or resp.headers.get("Mcp-Session-Id")
        return resp

    def end(self) -> int:
        """DELETE the session, as the adapter does on a clean exit."""
        request = urllib.request.Request(self.url, method="DELETE", headers={
            "Authorization": f"Bearer {self.psk}", "Mcp-Session-Id": self.session or ""})
        try:
            with urllib.request.urlopen(request, timeout=5) as resp:
                return resp.status
        except urllib.error.HTTPError as err:
            return err.code


def dock_rect(entry: dict) -> tuple[int, int, int, int]:
    rect = entry["rect"]
    return tuple(round(rect[key]) for key in ("x", "y", "w", "h"))


def dock_crop(rgba: bytes, frame: tuple[int, ...], roi: tuple[int, ...]) -> bytes:
    x, y, w, h = roi
    fx, fy, fw, fh = frame
    if not (fx <= x < x + w <= fx + fw and fy <= y < y + h <= fy + fh):
        raise ValueError("dock crop lies outside the native frame")
    first = 4 * ((y - fy) * fw + x - fx)
    return b"".join(rgba[offset:offset + 4 * w]
                    for offset in range(first, first + 4 * fw * h, 4 * fw))


def dock_popup_pixels(pixels: bytes, width: int) -> tuple[bool | None, dict]:
    """Absent, complete rectangle plus interior ink, or ambiguous."""
    if width <= 0:
        raise ValueError("invalid popup ROI width")
    height = len(pixels) // (4 * width)
    if height == 0 or len(pixels) != 4 * width * height:
        raise ValueError("invalid popup ROI dimensions")
    fill = bytes(DOCK_POPUP_RGB) + b"\xff"
    matches = [i // 4 for i in range(0, len(pixels), 4) if pixels.startswith(fill, i)]
    count = len(matches)
    if not count:
        return False, {"fill": 0, "ink": 0}
    left, right = min(i % width for i in matches), max(i % width for i in matches)
    top, bottom = matches[0] // width, matches[-1] // width
    ink_mask = bytearray()
    for y in range(top + 3, bottom - 2):
        for x in range(left + 3, right - 2):
            offset = 4 * (y * width + x)
            pixel = pixels[offset:offset + 3]
            ink_mask.append(all(abs(a - b) <= 16 for a, b in zip(pixel, DOCK_INK_RGB)))
    ink = sum(ink_mask)
    continuous = count >= (right - left + 1) * (bottom - top + 1) * 0.5
    complete = right - left >= 50 and bottom - top >= 12 and continuous and ink >= 16
    return True if complete else None, {
        "fill": count, "ink": ink, "bounds": [left, top, right, bottom],
        "ink_mask_sha256": hashlib.sha256(ink_mask).hexdigest(),
    }


def dock_early_observation(image: dict, move: tuple[int, int], hovered: int) -> bool:
    return (image["pointer_ns"][0] >= move[1]
            and image["acquisition_ns"][1] <= move[0] + 150_000_000
            and image["popup"][hovered] is False)


def dock_build_evidence(run: Run) -> dict:
    """Project only stable identity and the actual GPU adapter from private logs."""
    with run.log.open("rb") as log:
        lines = log.read(65_536).splitlines()
    adapter = None
    for line in lines:
        try:
            fields = json.loads(line).get("fields", {})
        except (UnicodeError, ValueError):
            continue
        if fields.get("message") == "windowed: GPU adapter selected":
            adapter = fields
            break
    if (not adapter or adapter.get("backend") != "Vulkan"
            or not str(adapter.get("device_name", "")).lower().startswith("llvmpipe")):
        raise Refused("dock witness did not establish actual Vulkan llvmpipe")
    checkout, tree = subprocess.run(
        ["git", "rev-parse", "HEAD", "HEAD^{tree}"], cwd=REPO, check=True, capture_output=True, text=True, timeout=3
    ).stdout.splitlines()
    with run.exe.open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    return {"harness_commit": checkout, "harness_tree": tree, "expected_build": run.dock_build_sha,
            "exe_sha256": digest, "config_sha256": hashlib.sha256(run.config.read_bytes()).hexdigest(),
            "backend": "Vulkan", "software_device": "llvmpipe", "hud_pid": run.pid}


def scenario_dock_countdown_tooltip(run: Run) -> None:
    """Tier L opt-in: observe two independent dock countdown visits in native root pixels."""
    from hud_x11_capture import Capture, CaptureError, NS, inside

    surface = "dock:countdown"
    captions = ("dock-tooltip-a", "dock-tooltip-b")
    labels = ("WWWWWWWWWWWWWWWWWWWW-A", "MMMMMMMMMMMMMMMMMMe\u0301B")
    outside = (10, 10)
    samples, moves, publishes = [], {}, []
    report = {"schema": 1, "samples": samples, "moves": moves, "publishes": publishes}
    sessions, images = [], {}
    capture = None
    stage = "owned startup"
    failure = None

    def require(condition, message):
        if not condition:
            raise ScenarioFailed(message, {"stage": stage})

    def project_status(status):
        displays = status.get("displays") or []
        require(status.get("pid") == run.pid and status.get("sha") == run.dock_build_sha,
                "the executable build and owned status PID must match")
        require(len(displays) == 1 and displays[0].get("primary") is True
                and tuple(displays[0].get(k) for k in ("x", "y", "width", "height")) == (0, 0, *SCREEN),
                "the status display must be the full private root at origin zero")
        dock = status.get("dock") or {}
        require(dock.get("capacity", 0) == 2 and dock.get("scale") == 1,
                "the scratch dock must admit two full-size rows")
        return status

    def move(phase, point):
        # The lower bound precedes the incumbent authenticated pre-motion guard.
        before = time.monotonic_ns()
        run.glide(*point)
        interval = before, time.monotonic_ns()
        moves[phase] = {"point": point, "interval_ns": interval}
        return interval

    def cards(status):
        entries = []
        for caption in captions:
            matches = [entry for entry in status.get("widgets") or [] if entry.get("session") == caption]
            require(len(matches) == 1 and matches[0].get("display") == 0
                    and isinstance(matches[0].get("s"), str),
                    "scope must resolve to exactly one drawn primary widget")
            entries.append(matches[0])
        return entries

    def publish(index, label, clipped):
        is_error, reply = sessions[index].call(
            "hud_publish", {"surface": surface, "ttl_ms": 60_000,
                            "params": {"label": label, "ends_in_ms": 60_000}}, timeout_s=3
        )
        cut = (reply.get("clipped") or {}).get("label")
        expires = reply.get("expires_in_ms")
        accepted = not is_error and reply.get("ok") is True
        publishes.append({"card": "AB"[index], "label": label, "accepted": accepted,
                          "label_characters_drawn": cut if type(cut) is int else None,
                          "expires_in_ms": expires if type(expires) is int else None})
        require(accepted and type(expires) is int and 0 < expires <= 60_000,
                "scoped countdown publish must be accepted with a finite TTL")
        require((type(cut) is int and 0 <= cut < len(label)) if clipped else "clipped" not in reply,
                "publication must establish the expected label fit")

    def sample(point, deadline):
        require(run.hud.poll() is None, "owned HUD disappeared during root sampling")
        meta, rgba = capture.sample(frame, point, deadline)
        pixels = [dock_popup_pixels(dock_crop(rgba, frame, roi), roi[2]) for roi in rois]
        entry = {**meta, "stage": stage, "popup": [state for state, _ in pixels],
                 "roi_pixels": [counts for _, counts in pixels], "rgba_sha256": hashlib.sha256(rgba).hexdigest()}
        samples.append(entry)
        images["last"] = (entry, rgba)
        return entry, rgba

    def observe(point, expected, *, minimum=0, limit, label):
        while time.monotonic_ns() < limit:
            entry, rgba = sample(point, limit)
            require(entry["popup"] != [True, True], "both dock popups appeared in the same root image")
            start, end = entry["acquisition_ns"]
            if minimum and any(value is True for value, want in zip(entry["popup"], expected) if want):
                require(end >= minimum, "a complete popup appeared before 180 ms")
                require(start >= minimum, "the first positive XGetImage bracket overlaps 180 ms")
            if entry["popup"] == expected and start >= minimum:
                images[label] = (entry, rgba)
                return rgba
            time.sleep(0.020)
        raise ScenarioFailed("bounded native observation did not reach expected pixels", {"stage": stage})

    def visit(point, hovered, label):
        interval = move(label, point)
        # Capture once after proven arrival. A late or partial early frame
        # cannot be used as evidence of absence.
        entry, rgba = sample(point, interval[0] + 150_000_000)
        images[f"{label}-early"] = (entry, rgba)
        require(not entry["popup"][hovered], "a complete popup appeared before 180 ms")
        require(dock_early_observation(entry, interval, hovered),
                "no unambiguous early negative by move-start plus 150 ms")
        return observe(point, [hovered == 0, hovered == 1], minimum=interval[0] + 180_000_000,
                       limit=interval[0] + 1_500_000_000, label=f"{label}-shown")

    try:
        run.expect("dock startup reports full capacity", lambda st: (st.get("dock") or {}).get("capacity") == 2)
        project_status(run.status())
        report.update(dock_build_evidence(run))
        capture = Capture(run.xvfb, run.display, run.xauthority)
        report["x11"] = {"display": run.display, **capture.ready}
        stage = "publish and identify the two scoped cards"
        move("outside", outside)
        for index, caption in enumerate(captions):
            sessions.append(SessionSmoke(run.smoke.url, run.psk, caption))
            run.mark()
            publish(index, labels[index], clipped=True)
        initial = project_status(run.settle())
        entries = cards(initial)
        require((initial["dock"]["rows"], initial["dock"]["overflow"]) == (2, []),
                "both independently published rows must be visible")
        require(entries[0]["s"] != entries[1]["s"], "two scopes must have different actual card identities")
        bounds = [dock_rect(entry) for entry in entries]
        require(all(inside(rect) and rect[2:] == (160, 52) for rect in bounds),
                "the root must contain both actual compact card bounds")
        a, b = bounds
        require(a[0] == b[0] and a[0] < SCREEN[0] // 4 and a[1] + a[3] <= b[1],
                "the two ordered, nonoverlapping narrow cards must be at the left edge")
        points = [(x + w // 2, y + h // 2) for x, y, w, h in bounds]
        roi_x, division = max(x + w for x, y, w, h in bounds) + 1, (points[0][1] + points[1][1]) // 2
        capture_right = min(SCREEN[0], roi_x + 512)
        frame = a[0], a[1], capture_right - a[0], b[1] + b[3] - a[1]
        rois = [(roi_x, a[1], capture_right - roi_x, division - a[1]),
                (roi_x, division, capture_right - roi_x, b[1] + b[3] - division)]
        title_areas = [(x + 8, y + 4, w - 16, 20) for x, y, w, _ in bounds]
        report.update(cards=bounds, regions=rois, title_areas=title_areas)
        stage = "settled native card pixels, no popup"
        baseline = observe(outside, [False, False], limit=time.monotonic_ns() + NS, label="baseline")
        require(all(dock_crop(baseline, frame, rect).count(bytes(DOCK_POPUP_RGB) + b"\xff") >= 100
                    for rect in bounds), "both compact cards must have real root pixels")

        stage = "first hover A"
        shown_a = visit(points[0], 0, "a")
        stage = "leave A"
        move("leave", outside)
        observe(outside, [False, False], limit=time.monotonic_ns() + NS, label="left")
        stage = "fresh reentry A"
        shown_a_again = visit(points[0], 0, "a-reentry")
        require(dock_crop(shown_a, frame, rois[0]) == dock_crop(shown_a_again, frame, rois[0]),
                "A reentry must restore the same full native popup pixels")
        stage = "direct transfer A to B"
        shown_b = visit(points[1], 1, "b-transfer")
        a_ink = images["a-shown"][0]["roi_pixels"][0]["ink_mask_sha256"]
        b_ink = images["b-transfer-shown"][0]["roi_pixels"][1]["ink_mask_sha256"]
        require(a_ink != b_ink, "the two scoped labels must produce distinct native popup ink")

        stage = "fit B while stationary and keep A"
        publish(1, "Fit", clipped=False)
        report["fit_reply_ns"] = time.monotonic_ns()
        observe(points[1], [False, False], limit=report["fit_reply_ns"] + NS, label="b-fit-dismissed")
        time.sleep(0.220)
        check, fitted = sample(points[1], time.monotonic_ns() + NS)
        images["b-fit-settled"] = (check, fitted)
        require(check["popup"] == [False, False], "fitting label must stay hidden while pointer is stationary")
        prior_titles = [dock_crop(shown_b, frame, roi) for roi in title_areas]
        final_titles = [dock_crop(fitted, frame, roi) for roi in title_areas]
        report["title_sha256"] = [[hashlib.sha256(pixels).hexdigest() for pixels in pair]
                                  for pair in zip(prior_titles, final_titles)]
        require(prior_titles[0] == final_titles[0] and prior_titles[1] != final_titles[1],
                "A's title must stay unchanged while B's fitting title visibly updates")
        final = project_status(run.status())
        require([(entry["s"], dock_rect(entry)) for entry in cards(final)]
                == [(entry["s"], dock_rect(entry)) for entry in entries],
                "both scoped identities and card bounds must survive the fitting update")
        with run.exe.open("rb") as binary:
            require(hashlib.file_digest(binary, "sha256").hexdigest() == report["exe_sha256"],
                    "the executable digest changed during the run")
        window_activations = [status.get("window_activations") for status in (initial, final)]
        require(window_activations[0] == window_activations[1], "passive movement raised the HUD activation count")
        report["window_activations"] = window_activations
        require(run.inj.calls == 5, "expected exactly five guarded XTEST moves and no other input")
        report["xtest_moves"] = run.inj.calls
        report["final_build"] = final["sha"]
    except ScenarioFailed as err:
        # The generic expectation/settle last-status values are never archived here.
        failure = ScenarioFailed(err.step, {"stage": stage})
    except Exception as err:  # A third-party response or environment string is not evidence.
        detail = str(err) if isinstance(err, CaptureError) else type(err).__name__
        failure = ScenarioFailed(f"{stage}: {detail}", {"stage": stage})
    finally:
        cleanup = {"sessions": []}
        if capture:
            try:
                cleanup["capture"] = capture.close()
            except Exception as err:
                cleanup["capture"] = {"error": type(err).__name__}
        for session in reversed(sessions):
            try:
                cleanup["sessions"].append(session.end())
            except Exception as err:
                cleanup["sessions"].append(type(err).__name__)
        report["cleanup"] = cleanup
        capture_clean = cleanup.get("capture") == {"returncode": 0, "forced": False, "reaped": True}
        if failure is None and (cleanup["sessions"] != [202, 202] or not capture_clean):
            failure = ScenarioFailed("capture or scoped cleanup was incomplete", {"stage": "cleanup"})
        report["verdict"] = "FAIL" if failure else "PASS"
        report["failure"] = failure.step if failure else None
        for name, (entry, rgba) in images.items():
            png = encode_png_rgba(*entry["rect"][2:], rgba)
            path = run.out / f"{DOCK_TOOLTIP_SCENARIO}.{name}.png"
            path.write_bytes(png)
            entry.setdefault("images", []).append({"name": path.name, "bytes": len(png),
                                                    "sha256": hashlib.sha256(png).hexdigest()})
        (run.out / f"{DOCK_TOOLTIP_SCENARIO}.json").write_text(json.dumps(report, indent=1), encoding="utf-8")
    if failure:
        raise failure


def dock_progress_fit_scale(screen_width: int) -> float:
    """Expected DockLayout::new scale for a single progress-bar dock row at 1x scale."""
    widest_row = DOCK_CAPTION_WIDTH_DP + DOCK_GAP_DP + DOCK_ROW_HEIGHT_DP * DOCK_PROGRESS_ASPECT
    return min(1.0, (DOCK_APERTURE_WIDTH_PCT * screen_width) / widest_row)


def dock_progress_entry(status: dict, caption: str) -> tuple[str, tuple[int, int, int, int], bool] | None:
    entries = status.get("widgets")
    if not isinstance(entries, list):
        raise ScenarioFailed("drawn widget entries unavailable", None)
    matches = [entry for entry in entries if entry.get("session") == caption]
    if not matches:
        return None
    entry = matches[0]
    identity, visible = entry.get("s"), entry.get("tooltip_visible")
    if (len(matches) != 1 or entry.get("display") != 0 or not isinstance(identity, str)
            or not identity.startswith("widget:") or type(visible) is not bool):
        raise ScenarioFailed("scoped progress did not identify one primary widget", None)
    return identity, dock_rect(entry), visible


def dock_progress_tint(before: bytes, after: bytes) -> tuple[int, int]:
    """Count pixels that brighten coherently in the stock on-surface layer."""
    if not before or len(before) != len(after) or len(before) % 4:
        raise ValueError("progress pixel pairs have different bounds")
    brighter = sum(all(after[i + c] - before[i + c] >= 4 for c in range(3))
                   for i in range(0, len(before), 4))
    return brighter, len(before) // 4


def scenario_dock_progress_hover(run: Run) -> None:
    """Tier L opt-in: hover one's shipped progress layer, then release only that scope."""
    from hud_x11_capture import Capture, CaptureError, NS, inside

    captions = ("dock-progress-a", "dock-progress-b")
    outside = (10, 10)
    fit = dock_progress_fit_scale(SCREEN[0])
    sessions: dict[int, SessionSmoke] = {}
    replies: list[int | str | None] = [None, None]
    images: dict[str, tuple[dict, bytes]] = {}
    report: dict = {"schema": 1, "captions": captions, "dock_scale": fit, "publishes": []}
    capture = None
    stage = "owned startup"
    failure = None

    def require(condition, message):
        if not condition:
            raise ScenarioFailed(message, {"stage": stage})

    def entries(status, rows):
        displays = status.get("displays") or []
        require(status.get("pid") == run.pid and status.get("sha") == run.dock_build_sha
                and len(displays) == 1 and displays[0].get("primary") is True
                and tuple(displays[0].get(k) for k in ("x", "y", "width", "height")) == (0, 0, *SCREEN),
                "owned progress build must match the private primary root")
        dock = status.get("dock") or {}
        scale = dock.get("scale")
        require(dock.get("rows") == rows and dock.get("capacity") == 2 and dock.get("overflow") == []
                and type(scale) in (float, int) and abs(scale - fit) <= 0.001,
                "the scratch dock must draw the expected rows at measured fit")
        return tuple(dock_progress_entry(status, caption) for caption in captions)

    def sample(point, deadline):
        require(run.hud.poll() is None, "owned HUD disappeared during progress root sampling")
        meta, rgba = capture.sample(frame, point, deadline)
        images["last"] = (meta, rgba)
        return meta, rgba

    def crops(rgba):
        return tuple(dock_crop(rgba, frame, card) for card in bounds)

    try:
        run.expect("dock startup reports progress capacity", lambda st: (st.get("dock") or {}).get("capacity") == 2)
        require(entries(run.settle(), 0) == (None, None), "progress fixture must begin empty")
        report.update(dock_build_evidence(run))
        run.glide(*outside)
        capture = Capture(run.xvfb, run.display, run.xauthority)
        report["x11"] = {"display": run.display, **capture.ready}
        root = (0, 0, *SCREEN)
        blank_meta, blank_root = capture.sample(root, outside, time.monotonic_ns() + NS)

        stage = "publish two independent progress rows"
        for index, (caption, progress) in enumerate(zip(captions, (0.25, 0.75))):
            sessions[index] = SessionSmoke(run.smoke.url, run.psk, caption)
            run.mark()
            sent_ns = time.monotonic_ns()
            is_error, reply = sessions[index].call("hud_publish", {
                "surface": "dock:progress-bar", "ttl_ms": 60_000,
                "params": {"label": ("Alpha", "Beta")[index], "progress": progress},
            }, timeout_s=3)
            expires = reply.get("expires_in_ms")
            accepted = not is_error and reply.get("ok") is True
            report["publishes"].append({"card": "AB"[index], "progress": progress, "accepted": accepted,
                                        "sent_ns": sent_ns,
                                        "expires_in_ms": expires if type(expires) is int else None})
            require(accepted and type(expires) is int and 0 < expires <= 60_000,
                    "scoped progress publish must have finite accepted lifetime")
        require(sessions[0].session != sessions[1].session, "progress publishes must use two real scopes")
        initial = run.settle()
        a, b = entries(initial, 2)
        require(a is not None and b is not None and a[0] != b[0] and not (a[2] or b[2]),
                "both scopes need distinct inactive drawn instances")
        card_a, card_b = bounds = (a[1], b[1])
        x, y, w, h = card_a
        require(all(inside(card) and abs(card[2] - DOCK_PROGRESS_ASPECT * card[3]) <= 7 for card in bounds)
                and x == card_b[0] and card_a[2:] == card_b[2:] and y + h <= card_b[1],
                "drawn progress rows must be separate, ordered, and preserve shipped geometry")
        frame = (x, y, w, card_b[1] + h - y)
        # Stay within the authored state layer, below the stock track and away from corners.
        patch = (x + w // 5, y + round(h * 0.82), w // 4, max(2, h // 12))
        pointer = (x + w // 2, y + h // 2)
        report.update(cards=bounds, tint_patch=patch, distinct_instances=True, distinct_scopes=True)

        stage = "establish settled baseline pixels"
        blank = dock_crop(blank_root, root, frame)
        images["blank"] = (blank_meta, blank)
        del blank_root
        blank_cards = crops(blank)
        baseline_meta, baseline = sample(outside, time.monotonic_ns() + NS)
        images["baseline"] = (baseline_meta, baseline)
        source_a, source_b = crops(baseline)
        for source, empty in zip((source_a, source_b), blank_cards):
            require(sum(max(abs(source[i + c] - empty[i + c]) for c in range(3)) >= 8
                        for i in range(0, len(source), 4)) >= w * h // 2,
                    "an admitted progress card did not establish substantial root pixels")
        reference = dock_crop(baseline, frame, patch)

        stage = "hover only the first shipped progress state layer"
        start = time.monotonic_ns()
        run.glide(*pointer)
        arrived = time.monotonic_ns()
        report["hover_motion"] = {"point": pointer, "interval_ns": [start, arrived]}
        early, pixels = sample(pointer, start + 150_000_000)
        images["a-early"] = (early, pixels)
        require(early["pointer_ns"][0] >= arrived and early["acquisition_ns"][1] <= start + 150_000_000
                and crops(pixels) == (source_a, source_b), "progress early sample was late or changed")
        due, limit = start + 180_000_000, start + 1_500_000_000
        while time.monotonic_ns() < limit:
            meta, pixels = sample(pointer, limit)
            current_a, current_b = crops(pixels)
            require(current_b == source_b, "hovering A changed the peer B card pixels")
            require(current_a == source_a or meta["acquisition_ns"][0] >= due,
                    "progress card changed before its authored dwell was proven")
            latest = dock_crop(pixels, frame, patch)
            brighter, total = dock_progress_tint(reference, latest)
            report["tint"] = {"brightened": brighter, "pixels": total,
                              "first_pair_rgba": [list(reference[:4]), list(latest[:4])]}
            if brighter * 10 >= total * 9:
                require(due <= meta["acquisition_ns"][0] <= meta["acquisition_ns"][1] <= limit,
                        "authored progress tint appeared outside its proven dwell bracket")
                images["a-due"] = (meta, pixels)
                break
            time.sleep(0.020)
        require("a-due" in images, "did not observe A's authored progress tint")
        require(entries(run.status(), 2) == ((*a[:2], True), b),
                "only A's original live progress state may become active")
        report["hover_flags"] = [True, False]

        stage = "release A through its real scoped transport"
        # The reply floors remaining milliseconds after our send, making
        # each send-time-plus-remaining value a conservative expiry bound.
        expiry_floor = min(publish["sent_ns"] + publish["expires_in_ms"] * 1_000_000
                           for publish in report["publishes"])
        start = time.monotonic_ns()
        limit = start + NS
        report["exit_deadline_ns"] = limit
        report["earliest_expiry_bound_ns"] = expiry_floor
        require(limit < expiry_floor, "natural expiry could overlap the one-second scoped exit witness")
        session_a = sessions.pop(0)
        try:
            replies[0] = session_a.end()
        finally:
            report["a_delete"] = {"status": replies[0], "interval_ns": [start, time.monotonic_ns()]}
        require(replies[0] == 202 and report["a_delete"]["interval_ns"][1] <= limit,
                "A's scoped DELETE did not complete within one second")
        while time.monotonic_ns() < limit:
            meta, pixels = sample(pointer, limit)
            current_a, current_b = crops(pixels)
            require(current_b == source_b, "A's exit moved or repainted the surviving peer card")
            if current_a == blank_cards[0]:
                images["a-exit"] = (meta, pixels)
                break
            time.sleep(0.020)
        require("a-exit" in images, "A's exited row did not clear the original root slot")
        final = run.status()
        report["exit_status_ns"] = time.monotonic_ns()
        require(report["exit_status_ns"] <= limit and entries(final, 1) == (None, b),
                "A must disappear and preserve B's exact drawn identity and slot within one second")
        report["same_b_instance_and_rect"] = True
        activations = [status.get("window_activations") for status in (initial, final)]
        require(type(activations[0]) is int and activations[0] == activations[1] and run.inj.calls == 2,
                "progress proof must use two guarded passive moves and no activation")
        with run.exe.open("rb") as binary:
            require(hashlib.file_digest(binary, "sha256").hexdigest() == report["exe_sha256"],
                    "the executable digest changed during the run")
        report.update(window_activations=activations, xtest_moves=run.inj.calls, final_build=final["sha"])
    except ScenarioFailed as err:
        failure = ScenarioFailed(err.step, {"stage": stage})
    except Exception as err:
        detail = str(err) if isinstance(err, CaptureError) else type(err).__name__
        failure = ScenarioFailed(f"{stage}: {detail}", {"stage": stage})
    finally:
        cleanup: dict = {"sessions": replies}
        if capture is not None:
            try:
                cleanup["capture"] = capture.close()
            except Exception as err:
                cleanup["capture"] = {"error": type(err).__name__}
        for index, session in reversed(list(sessions.items())):
            try:
                replies[index] = session.end()
            except Exception as err:
                replies[index] = type(err).__name__
        if failure is None and (replies != [202, 202]
                or cleanup.get("capture") != {"returncode": 0, "forced": False, "reaped": True}):
            failure = ScenarioFailed("capture or scoped cleanup was incomplete", {"stage": "cleanup"})
        report.update(cleanup=cleanup, verdict="FAIL" if failure else "PASS",
                      failure=failure.step if failure else None)
        report["images"] = {}
        for name, (meta, rgba) in images.items():
            png = encode_png_rgba(*frame[2:], rgba)
            path = run.out / f"{DOCK_PROGRESS_SCENARIO}.{name}.png"
            path.write_bytes(png)
            report["images"][name] = {"capture": meta, "crop": frame, "name": path.name, "bytes": len(png),
                                      "png_sha256": hashlib.sha256(png).hexdigest(),
                                      "rgba_sha256": hashlib.sha256(rgba).hexdigest()}
        (run.out / f"{DOCK_PROGRESS_SCENARIO}.json").write_text(json.dumps(report, indent=1), encoding="utf-8")
    if failure:
        raise failure


def scenario_windows_dock_progress_hover(run: Run) -> None:
    """Tier W opt-in: observe scoped progress hover and exit on the owned desktop."""
    captions = ("dock-progress-a", "dock-progress-b")
    second = 1_000_000_000
    sessions: dict[int, SessionSmoke] = {}
    deletes: list[int | None] = [None, None]
    report: dict = {"schema": 1, "captions": captions, "moves": [], "publishes": []}
    failure = None

    def require(condition: bool, step: str) -> None:
        if not condition:
            raise ScenarioFailed(step, None)

    def entries(status: dict, rows: int) -> tuple:
        displays = status.get("displays") or []
        require(run.hud.poll() is None and status.get("pid") == run.pid
                and status.get("sha") == run.dock_build_sha and WIN.screen_size() == screen
                and len(displays) == 1 and displays[0].get("primary") is True
                and tuple(displays[0].get(k) for k in ("x", "y", "width", "height")) == (0, 0, *screen),
                "owned Windows dock PID, build or display changed")
        dock = status.get("dock") or {}
        scale = dock.get("scale")
        require(dock.get("rows") == rows and dock.get("capacity") == 2 and dock.get("overflow") == []
                and type(scale) in (float, int) and abs(scale - fit) <= 0.001,
                "Windows progress dock did not keep its measured capacity and fit")
        return tuple(dock_progress_entry(status, caption) for caption in captions)

    def owns(point: tuple[int, int]) -> bool:
        return (run.hud.poll() is None and WIN.screen_size() == screen and WIN.system_dpi() == 96
                and WIN.fullscreen_window(run.pid) == owner["hwnd"]
                and WIN.foreground_identity() == owner and WIN.window_at(point) == owner)

    def at(point: tuple[int, int]) -> bool:
        x, y = WIN.cursor_position()
        return abs(x - point[0]) <= 1 and abs(y - point[1]) <= 1 and WIN.window_at((x, y)) == owner

    def move(point: tuple[int, int], origin: tuple[int, int] | None = None) -> int:
        started = None

        def before_send() -> None:
            nonlocal started
            require(owns(point) and (origin is None or at(origin)),
                    "Windows dock did not own the physical move before SendInput")
            started = time.monotonic_ns()

        prior = len(run.inj.calls)
        run.inj.move_abs(*point, before_send=before_send)
        receipts = run.inj.calls[prior:]
        require(started is not None and len(receipts) == 1
                and receipts[0]["what"] == f"move {point[0]},{point[1]}"
                and receipts[0]["requested"] == receipts[0]["sent"] == 1,
                "Windows dock move was not submitted once in full")
        deadline = started + 150_000_000
        while not at(point) and time.monotonic_ns() < deadline:
            require(owns(point), "Windows dock lost physical ownership before cursor arrival")
            time.sleep(0.005)
        arrived = time.monotonic_ns()
        require(owns(point) and at(point) and arrived <= deadline,
                "Windows dock did not own the verified physical cursor arrival")
        report["moves"].append({"point": point, "interval_ns": [started, arrived], "receipt": receipts[0]})
        return started

    try:
        screen = WIN.screen_size()
        hwnd = WIN.fullscreen_window(run.pid)
        require(hwnd is not None and WIN.system_dpi() == 96 and min(screen) > 20,
                "Windows dock requires an owned fullscreen primary with identity scale")
        owner = {"hwnd": hwnd, "pid": run.pid}
        fit = dock_progress_fit_scale(screen[0])
        require(entries(run.settle(), 0) == (None, None), "Windows dock must start with no scoped rows")
        with run.exe.open("rb") as binary:
            digest = hashlib.file_digest(binary, "sha256").hexdigest()
        report.update(pid=run.pid, screen=screen, dock_scale=fit, exe_sha256=digest, build=run.dock_build_sha)
        outside = (10, 10)
        move(outside)

        for index, (caption, progress) in enumerate(zip(captions, (0.25, 0.75))):
            sessions[index] = SessionSmoke(run.smoke.url, run.psk, caption)
            run.mark()
            sent_ns = time.monotonic_ns()
            error, payload = sessions[index].call("hud_publish", {
                "surface": "dock:progress-bar", "ttl_ms": 60_000,
                "params": {"label": ("Alpha", "Beta")[index], "progress": progress},
            }, timeout_s=3)
            ttl = payload.get("expires_in_ms")
            require(not error and payload.get("ok") is True and type(ttl) is int and 0 < ttl <= 60_000,
                    "Windows progress publish did not return finite accepted lifetime")
            report["publishes"].append({"sent_ns": sent_ns, "expires_in_ms": ttl})
        require(sessions[0].session != sessions[1].session, "Windows progress publishes shared a scope")

        initial = run.settle()
        a, b = entries(initial, 2)
        presented = initial.get("frames_presented")
        require(a is not None and b is not None and a[0] != b[0] and not (a[2] or b[2]),
                "Windows progress did not draw two independently scoped, inactive instances")
        require(type(presented) is int and presented > 0, "Windows progress baseline has no presentation")
        x, y, w, h = a[1]
        bx, by, bw, bh = b[1]
        require(x == bx and (w, h) == (bw, bh) and 0 <= y < y + h <= by < by + bh <= screen[1]
                and 0 <= x < x + w <= screen[0] and abs(h - DOCK_ROW_HEIGHT_DP * fit) <= 1
                and abs(w - DOCK_ROW_HEIGHT_DP * fit * DOCK_PROGRESS_ASPECT) <= 1
                and not (x <= outside[0] < x + w and y <= outside[1] < by + bh),
                "Windows progress quads do not match separate rows in the live primary")
        report.update(rects=[a[1], b[1]], distinct_scopes=True, distinct_instances=True)
        target = (x + w // 2, y + h // 2)
        start = move(target, outside)
        deadline = start + 1_500_000_000
        while time.monotonic_ns() < deadline:
            status = run.status()
            current_a, current_b = entries(status, 2)
            observed = time.monotonic_ns()
            require(owns(target) and at(target) and current_a is not None and current_a[:2] == a[:2]
                    and current_b == b, "Windows progress hover lost its target or changed B")
            if current_a[2] and status.get("frames_presented", 0) > presented:
                require(observed <= deadline, "Windows progress hovered frame missed its observation deadline")
                presented = status["frames_presented"]
                report.update(hover_flags=[True, False], hover_observed_ns=observed, hover_presented=presented)
                break
            time.sleep(0.020)
        require("hover_flags" in report, "Windows progress never presented an A-only hover")

        expiry_floor = min(item["sent_ns"] + item["expires_in_ms"] * 1_000_000 for item in report["publishes"])
        start = time.monotonic_ns()
        deadline = start + second
        report.update(exit_deadline_ns=deadline, earliest_expiry_bound_ns=expiry_floor)
        require(deadline < expiry_floor, "natural expiry could overlap the Windows scoped exit witness")
        deletes[0] = sessions.pop(0).end()
        closed = time.monotonic_ns()
        report["a_delete"] = {"status": deletes[0], "interval_ns": [start, closed]}
        require(deletes[0] == 202 and closed <= deadline, "Windows A did not complete scoped DELETE in one second")
        while time.monotonic_ns() < deadline:
            status = run.status()
            rows = (status.get("dock") or {}).get("rows")
            require(rows in (1, 2), "Windows scoped exit changed the dock unexpectedly")
            current_a, current_b = entries(status, rows)
            observed = time.monotonic_ns()
            require(owns(target) and at(target) and current_b == b, "Windows scoped exit changed the peer or cursor")
            if rows == 1 and current_a is None and status.get("frames_presented", 0) > presented:
                require(observed <= deadline, "Windows A did not leave its drawn slot in one second")
                report.update(exit_observed_ns=observed, exit_presented=status["frames_presented"],
                              same_b_instance_and_rect=True)
                break
            time.sleep(0.020)
        require("exit_observed_ns" in report, "Windows scoped exit left A drawn")
        require(type(initial.get("window_activations")) is int
                and initial["window_activations"] == status.get("window_activations") and len(run.inj.calls) == 2,
                "Windows dock witness exceeded passive input custody")
        with run.exe.open("rb") as binary:
            require(hashlib.file_digest(binary, "sha256").hexdigest() == digest,
                    "Windows dock witness executable changed")
    except Exception as error:
        failure = error.step if isinstance(error, ScenarioFailed) else type(error).__name__
    finally:
        for index, session in reversed(list(sessions.items())):
            try:
                deletes[index] = session.end()
            except (OSError, RequestFailure):
                pass
        if deletes != [202, 202]:
            failure = failure or "Windows progress scoped cleanup was incomplete"
        report.update(deletes=deletes, verdict="FAIL" if failure else "PASS", failure=failure)
        (run.out / f"{DOCK_PROGRESS_SCENARIO}.json").write_text(json.dumps(report, indent=1), encoding="utf-8")
    if failure:
        raise ScenarioFailed(failure, None)


def entry_held(surfaces: dict, surface: str) -> bool:
    return any(e.get("s") == surface and e.get("held") for e in surfaces.get("surfaces") or [])


def scenario_sessions(run: Run) -> None:
    """Tier L: two labeled sessions on one pairing each publish a
    card; pressing B's answers only B (not A, not the unscoped caller), both
    are listed in /admin/status, and B's clean exit takes only its card."""
    zone, url = "zone:notification-area", run.smoke.url
    a, b = SessionSmoke(url, run.psk, "gesture-a"), SessionSmoke(url, run.psk, "gesture-b")
    try:
        run.glide(1, 1)  # a card arriving under a resting pointer is press-guarded
        # Two captioned cards outgrow tier L's 180 px zone, so B's newer card
        # covers A's slot; A's card is retained and draws again once B exits.
        for who, name in ((a, "a"), (b, "b")):
            run.mark()
            key = f"gesture-session-{name}"
            is_error, reply = who.call("hud_publish", {"surface": zone, "key": key, "ttl_ms": 0, "content": {
                "body": "Session gesture check", "actions": [{"label": name.upper(), "callback_id": f"{key}-pick"}]}})
            if is_error:
                raise ScenarioFailed(f"session {name} publish refused", {"code": reply.get("code"), "hint": reply.get("hint")})
            run.step(f"session {name} publish {zone} key={key}")
            run.expect(f"session {name} card drawn", lambda st, key=key: bool(
                (c := notification_entry(st, key)) and c["state"] != "exiting"))
        # The harness's own initialize opened an unlabeled session it never uses.
        labels = sorted(s["label"] for s in run.status().get("sessions") or [] if s.get("label"))
        if labels != ["gesture-a", "gesture-b"]:
            raise ScenarioFailed("/admin/status lists both sessions", {"labels": labels})
        run.settle()
        run.click(f"{zone}/gesture-session-b/0")
        _, got = b.call("hud_input", {"wait_ms": int(SETTLE_S * 1000)})
        items = got.get("items") or []
        if [i.get("action") for i in items] != ["gesture-session-b-pick"]:
            raise ScenarioFailed("B's press answers B", {"items": items})
        b.call("hud_input", {"ack": [i["id"] for i in items]})
        _, other = a.call("hud_input", {})
        if other.get("items") or run.inputs():
            raise ScenarioFailed("B's answer reaches neither A nor the unscoped caller",
                                 {"a": other.get("items"), "unscoped": run.inputs()})
        run.mark()
        if (status := b.end()) != 202:
            raise ScenarioFailed("B's DELETE releases it", {"status": status})
        run.step("session b DELETE")
        run.expect("B's exit takes only its card", lambda st: notification_entry(st, "gesture-session-b") is None
                   and notification_entry(st, "gesture-session-a") is not None, timeout_s=1.0)
        if not entry_held(a.ok("hud_surfaces"), zone):
            raise ScenarioFailed("A still holds its card", {})
    finally:
        for who in (a, b):
            who.end()


def scenario_dock_roster(run: Run) -> None:
    """Tier L: two labeled sessions appear in /admin/status dock.roster in
    arrival order; a callback card marks only its session waiting; a dock
    widget moves its row to the widget section; clean exit removes the row."""
    zone, url = "zone:notification-area", run.smoke.url
    a, b = SessionSmoke(url, run.psk, "roster-a"), SessionSmoke(url, run.psk, "roster-b")
    try:
        def find_row(st: dict, name: str) -> dict | None:
            rows = ((st.get("dock") or {}).get("roster") or {}).get("rows") or []
            return next((r for r in rows if r.get("session") == name), None)

        st = run.expect(
            "both sessions appear as caption-only roster rows",
            lambda s: (
                bool((s.get("dock") or {}).get("roster", {}).get("expanded"))
                and (ra := find_row(s, "roster-a")) is not None
                and (rb := find_row(s, "roster-b")) is not None
                and ra["section"] == "roster"
                and rb["section"] == "roster"
                and ra["drawn"] and rb["drawn"]
                and ra["rect"]["y"] < rb["rect"]["y"]
            ),
            timeout_s=1.0,
        )
        if find_row(st, "roster-a")["marks"] != [] or find_row(st, "roster-b")["marks"] != []:
            raise ScenarioFailed("idle sessions start unmarked", {"roster": st["dock"]["roster"]})

        run.mark()
        is_error, reply = a.call("hud_publish", {
            "surface": zone, "key": "roster-ask", "ttl_ms": 0,
            "content": {"body": "Roster waiting check", "actions": [{"label": "OK", "callback_id": "ok"}]},
        })
        if is_error:
            raise ScenarioFailed("roster-a question publish refused", reply)
        run.step("roster-a publishes waiting card")
        run.expect(
            "roster-a marked waiting while roster-b stays unmarked",
            lambda s: (
                (ra := find_row(s, "roster-a")) is not None and ra["marks"] == ["waiting"]
                and (rb := find_row(s, "roster-b")) is not None and rb["marks"] == []
            ),
            timeout_s=1.0,
        )

        run.mark()
        is_error, reply = b.call("hud_publish", {
            "surface": "dock:progress-bar", "ttl_ms": 60_000,
            "params": {"label": "Build", "progress": 0.5},
        })
        if is_error:
            raise ScenarioFailed("roster-b dock widget publish refused", reply)
        run.step("roster-b publishes dock:progress-bar")
        run.expect(
            "roster-b moves to widget section while roster-a stays in roster",
            lambda s: (
                (rb := find_row(s, "roster-b")) is not None and rb["section"] == "widget"
                and (ra := find_row(s, "roster-a")) is not None and ra["section"] == "roster"
            ),
            timeout_s=1.0,
        )

        # R10.9 S1: hover roster-a -> × appears at close_rect -> press × -> row and card gone.
        def mid(r: dict) -> tuple[int, int]:
            return (int(r["x"] + r["w"] / 2), int(r["y"] + r["h"] / 2))

        # Exercise the adapter's scoped notification and private hook poll
        # with real pointer and keyboard input, independently of a live client.
        state = {"jsonrpc": "2.0", "method": "notifications/tze/session_state",
                 "params": {"state": "working", "reply_turn": 23}}
        with b._open(urllib.request.Request(url, data=json.dumps(state).encode(),
                     headers={"Content-Type": "application/json", "Authorization": f"Bearer {run.psk}"}), 5):
            pass
        st = run.expect("roster-b reports working", lambda s: "working" in find_row(s, "roster-b")["marks"])
        run.glide(*mid(find_row(st, "roster-b")["rect"]))
        def reply(st: dict, chars: int | None) -> dict | None:
            row = find_row(st, "roster-b")
            if (row and row["reply_send"] == (chars is not None)
                    and row["reply_draft_chars"] == chars):
                return row["reply_rect"]
            return None

        ready = run.expect("roster-b hover offers Reply",
                           lambda st: find_row(st, "roster-b")["close_rect"] and reply(st, None))
        run.mark()
        run.glide(*mid(reply(ready, None)))
        run.inj.click()
        run.expect("Reply opens the empty editor with Send", lambda st: reply(st, 0))
        text = "use staging"
        run.type(text)
        typed = run.expect("Send targets the complete draft", lambda st: reply(st, len(text)))
        run.snapshot("dock-roster.instruction")
        run.glide(*mid(reply(typed, len(text))))
        run.inj.click()
        run.step("press Send on roster-b")
        response = b.rpc("tools/call", {"name": "hud_input", "_meta": {"tze-hud/turn": 23},
                                        "arguments": {"wait_ms": int(SETTLE_S * 1000)}})
        items = json.loads(response["content"][0]["text"])["items"]
        if len(items) != 1 or items[0].get("s") != "dock:session" or items[0].get("text") != text:
            raise ScenarioFailed("roster-b receives the typed instruction", {"count": len(items)})
        b.ok("hud_input", {"ack": [items[0]["id"]]})

        ra_rect = find_row(run.scene(), "roster-a")["rect"]
        run.glide(*mid(ra_rect))
        hovered = run.expect(
            "hovering roster-a reveals its trailing close_rect",
            lambda s: (ra := find_row(s, "roster-a")) is not None and ra.get("close_rect") is not None,
            timeout_s=1.0,
        )
        close_rect = find_row(hovered, "roster-a")["close_rect"]
        run.mark()
        run.glide(*mid(close_rect))
        run.inj.click()
        run.step("press × on roster-a")
        run.expect(
            "pressing × removes roster-a and its waiting card while roster-b remains",
            lambda s: (
                find_row(s, "roster-a") is None
                and find_row(s, "roster-b") is not None
                and not any(n.get("key") == "roster-ask" for n in (s.get("notifications") or []))
            ),
            timeout_s=1.0,
        )

        run.mark()
        if (status := b.end()) != 202:
            raise ScenarioFailed("roster-b DELETE releases it", {"status": status})
        run.step("roster-b DELETE")
        run.expect(
            "roster-b leaves dock.roster within 1 s",
            lambda s: isinstance(s.get("dock"), dict) and find_row(s, "roster-b") is None,
            timeout_s=1.0,
        )
    finally:
        for who in (a, b):
            who.end()


def held_press_on_retired_card(run: Run, key: str, retire: Callable[[], None], what: str) -> None:
    """Press A's action, retire that card while the button is down, release:
    the retired publication's press must send nothing."""
    open_card(run, key)
    run.point(f"zone:notification-area/{key}/0")
    run.settle()  # the hover frame first, so only the press can satisfy the next settle
    run.mark()
    run.inj.button(True)
    run.step("button down (held)")
    try:
        # The pressed visual draws a frame: the HUD has handled the press on
        # A's card before the MCP call can retire it.
        run.settle()
        retire()
        run.settle()
    finally:
        run.mark()
        run.inj.button(False)
        run.step("button up")
    run.observe_for(f"releasing after {what} activates nothing",
                    lambda st: all(c.get("chosen") is None for c in st.get("notifications") or []), 0.5)
    # Wait out a late stale activation rather than reading the queue once.
    if items := run.inputs(wait_ms=500):
        raise ScenarioFailed(f"releasing after {what} sends nothing", {"items": items, "status": run.status()})


def scenario_held_press(run: Run) -> None:
    """hud-bz9bv.6 AC2/AC10: a press held across a same-key replace, or across
    a keyed clear, never activates on release; the replacement still answers."""
    zone = "zone:notification-area"
    replaced = "gesture-held-replace"
    fresh = [{"label": "Third", "callback_id": f"{replaced}-third"},
             {"label": "Fourth", "callback_id": f"{replaced}-fourth"}]

    def replace() -> None:
        run.publish(zone, key=replaced, ttl_ms=0, content={"body": "Replaced gesture check", "actions": fresh})
        run.expect("the same-key replace is drawn", lambda st: keyed_cards(st, replaced) == [["Third", "Fourth"]])

    held_press_on_retired_card(run, replaced, replace, "a same-key replace")
    run.click(f"{zone}/{replaced}/0")
    take_card_answer(run, replaced, f"{replaced}-third")

    cleared = "gesture-held-clear"

    def clear() -> None:
        run.mark()
        run.smoke.ok("hud_clear", {"surface": zone, "key": cleared})
        run.step(f"hud_clear {zone} key={cleared}")
        run.expect("the keyed clear removes the card", lambda st: not keyed_cards(st, cleared))

    held_press_on_retired_card(run, cleared, clear, "a keyed clear")


PRESS_HOLD_WINDOW_MS = 4000


def press_across_answer_window(run: Run, key: str, release_on_button: bool) -> None:
    """Press a question that uses the owner's answer window, keep the button
    down past the deadline, then release on the button or off the card."""
    run.glide(1, 1)
    published = time.monotonic()
    run.publish("zone:notification-area", key=key,  # no ttl_ms: the answer window
                content={"body": "Owned gesture check", "actions": [
                    {"label": "First", "callback_id": f"{key}-first"},
                    {"label": "Second", "callback_id": f"{key}-second"}]})
    run.expect(f"card {key} geometry", lambda s: bool(
        (card := notification_entry(s, key)) and card["state"] != "exiting"))
    run.point(f"zone:notification-area/{key}/0")
    run.mark()
    run.inj.button(True)
    run.step("button down (held)")
    try:
        late = PRESS_HOLD_WINDOW_MS / 1000 + 0.6 - (time.monotonic() - published)
        if late <= 0.6:
            raise ScenarioFailed("the press began well before the deadline", {"left_s": late - 0.6})
        time.sleep(late)
        run.expect(f"card {key} held past its deadline", lambda s: bool(
            (card := notification_entry(s, key)) and card["state"] != "exiting"))
        if not release_on_button:
            run.glide(1, 1)
    finally:
        run.mark()
        run.inj.button(False)
        run.step("button up")


def scenario_press_hold(run: Run) -> None:
    """hud-ohgc9.13: a press begun before a short answer window's deadline
    keeps the card; releasing on the button answers, releasing off it
    expires the card at once with nothing sent."""
    original = run.config.read_text(encoding="utf-8")
    run.config.write_text(original.replace(
        "[runtime]\n", f"[runtime]\nanswer_window_ms = {PRESS_HOLD_WINDOW_MS}\n", 1), encoding="utf-8")
    run.step(f"config answer_window_ms = {PRESS_HOLD_WINDOW_MS}")
    try:
        restart_owned(run)
        key = "gesture-press-hold"
        press_across_answer_window(run, key, release_on_button=True)
        take_card_answer(run, key, f"{key}-first")
        off = "gesture-press-hold-off"
        press_across_answer_window(run, off, release_on_button=False)
        run.expect(f"card {off} expired at release", lambda st: notification_entry(st, off) is None)
        if items := run.inputs(wait_ms=500):
            raise ScenarioFailed("a release off the card sends nothing", {"items": items, "status": run.status()})
    finally:
        run.config.write_text(original, encoding="utf-8")
        run.step("config restored")
        restart_owned(run)


def scenario_card_hold(run: Run) -> None:
    """A destructive action ignores a tap and fires once when held past
    `notification.action.hold.ms` (default 600 ms)."""
    key = "gesture-card-hold"
    open_card(run, key, actions=[{"label": "Delete", "callback_id": f"{key}-delete", "role": "destructive"},
                                 {"label": "Keep", "callback_id": f"{key}-keep"}])
    target = f"zone:notification-area/{key}/0"
    run.click(target)
    run.observe_for("a tap on a destructive action chooses nothing",
                    lambda st: (card := notification_entry(st, key)) is not None and card.get("chosen") is None, 1.0)
    if items := run.inputs(wait_ms=500):
        raise ScenarioFailed("a tap on a destructive action sends nothing", {"items": items, "status": run.status()})
    run.point(target)
    run.mark()
    run.inj.button(True)
    run.step("button down (held)")
    try:
        time.sleep(1.0)
    finally:
        run.mark()
        run.inj.button(False)
        run.step("button up")
    take_card_answer(run, key, f"{key}-delete")


def scenario_press_guard(run: Run) -> None:
    """A keyed card that arrives under a resting pointer ignores a click for
    `notification.press_guard.ms` (default 400 ms); once `guarded` clears, a
    click at the same spot answers."""
    key = "gesture-press-guard"
    open_card(run, key)
    target = f"zone:notification-area/{key}/0"
    run.point(target)
    run.smoke.ok("hud_clear", {"surface": "zone:notification-area", "key": key})
    run.expect(f"card {key} gone", lambda st: notification_entry(st, key) is None)
    run.settle()
    # The pointer rests where the card will draw again.
    run.publish("zone:notification-area", key=key, ttl_ms=0,
                content={"body": "Owned gesture check", "actions": [
                    {"label": "First", "callback_id": f"{key}-first"},
                    {"label": "Second", "callback_id": f"{key}-second"}]})
    run.expect(f"card {key} guarded", lambda st: bool((card := notification_entry(st, key)) and card.get("guarded")),
               interval_s=0.01)
    run.click()
    if items := run.inputs(wait_ms=500):
        raise ScenarioFailed("a click on an arriving card sends nothing", {"items": items, "status": run.status()})
    run.expect(f"card {key} no longer guarded",
               lambda st: (card := notification_entry(st, key)) is not None and not card.get("guarded"))
    run.expect("the hand returns without motion", lambda st: st.get("cursor") == "hand")
    run.click()
    take_card_answer(run, key, f"{key}-first")


def tab_to_card_action(run: Run, surface: str, key: str, index: int) -> None:
    """Traverse one drawer and the rendered card in order, starting in the composer."""
    # These four controls all report tile focus. Check a fresh frame for
    # each. The Rust event-loop test checks the exact focused node IDs.
    for stop in ("tab", "Aa", "minimize", "close"):
        run.key("Tab")
        status = run.settle()
        portal = portal_entry(status, surface)
        card = notification_entry(status, key)
        if (not portal or portal["focus"] != "tile" or not card
                or card["focus"] is not None or card.get("reveal")):
            raise ScenarioFailed(f"Tab visits drawer {stop} before the card", {"portal": portal, "card": card})
    if any(r["field"] == "body" for r in card.get("reveal_sources", [])):
        run.key("Tab")
        run.expect("Tab reveals the clipped body before its controls",
                   lambda st: notification_entry(st, key)["reveal"]["field"] == "body")
    controls = ["close", *(["goto"] if card.get("goto") else []), *range(index + 1)]
    for control in controls:
        run.key("Tab")
        run.expect(f"Tab focuses card {key} control {control}",
                   lambda st: notification_entry(st, key)["focus"] == control)


def scenario_card_keyboard(run: Run) -> None:
    """R14.2 S2: composer focus wraps with Tab to action two; Enter answers once."""
    key, surface = "gesture-card-keys", "portal:gesture-card-keys"
    open_portal(run, surface, "Keyboard", count=2)
    run.click(f"{surface}/composer")
    run.expect("composer focused before card", on(surface, lambda p: p["focus"] == "composer"))
    open_card(run, key)
    tab_to_card_action(run, surface, key, 1)
    run.key("Return")
    take_card_answer(run, key, f"{key}-second")
    run.expect("answer keeps the drawer open", lambda st: portal_entry(st, surface) is not None)


def scenario_card_dismiss(run: Run) -> None:
    """R14.2 S3: the reported close target emits one kind=dismiss item."""
    key = "gesture-card-dismiss"
    open_card(run, key)
    run.click(f"zone:notification-area/{key}/close")
    take_card_answer(run, key, "dismiss", dismiss=True)


def scenario_card_copy(run: Run) -> None:
    """hud-ljhku.8 R8.2: a pointer press copies locally and leaves the card."""
    key, text = "gesture-card-copy", "cargo test -p example — job-42"
    open_card(run, key, actions=[{"label": "Copy cmd", "copy": text}])
    writes = run.status()["clipboard_writes"]
    run.click(f"zone:notification-area/{key}/0")
    expected = "copied" if WINDOWS else "copy_failed"
    run.expect("one local clipboard attempt and the card remains", lambda st: (
        st["clipboard_writes"] == writes + 1
        and (card := notification_entry(st, key))
        and card["chosen"] is None
        and card["actions"][0].get("feedback") == expected
    ))
    if WINDOWS and WIN.clipboard_text() != text:
        raise ScenarioFailed("the real clipboard holds the published text", run.status())
    run.snapshot("card-copy.feedback")
    if items := run.inputs(wait_ms=250):
        raise ScenarioFailed("copy queues no agent input", {"items": items})


def pair_request(run: Run, code: str) -> tuple[int, dict]:
    """POST /pair for a throwaway agent; the body and code are never logged."""
    body = json.dumps({"agent": "gesture-pair", "code": code}).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{run.port}/pair", data=body, method="POST")
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as error:
        return error.code, json.loads(error.read() or b"{}")


def open_pairing_card(run: Run) -> None:
    subprocess.run([str(run.exe), "--pair"], check=True, capture_output=True, timeout=20)
    run.expect("the pairing card with its Copy and close controls", lambda st: (
        (card := st.get("system_card")) and card["kind"] == "pairing"
        and set(card.get("controls") or {}) >= {"code", "mcp", "close"}
    ))


def unpair_by_hand(run: Run, agent: str) -> None:
    """Drop `[agents.<agent>]` from the run's agents.toml (the HUD reloads hand edits)."""
    path = run.config_dir / "agents.toml"
    kept, skipping = [], False
    for line in path.read_text(encoding="utf-8").splitlines(keepends=True):
        if line.startswith("["):
            skipping = line.strip() in {f"[agents.{agent}]", f'[agents."{agent}"]'}
        if not skipping:
            kept.append(line)
    path.write_text("".join(kept), encoding="utf-8")


def scenario_pairing_card_copy(run: Run) -> None:
    """hud-h51u7.8.15: pairing card Copy code / MCP URL and x close, no focus taken (informational)."""
    try:
        pairing_card_copy(run)
    finally:
        unpair_by_hand(run, "gesture-pair")


def pairing_card_copy(run: Run) -> None:
    foreground = WIN.foreground_pid()
    open_pairing_card(run)

    def copy(control: str) -> str:
        writes = run.status()["clipboard_writes"]
        run.click(f"system-card/{control}")
        run.expect(f"{control} copied, the card stays", lambda st: (
            st["clipboard_writes"] == writes + 1
            and (st.get("system_card") or {}).get("kind") == "pairing"
            and st["system_card"]["controls"][control]["feedback"] == "copied"
        ))
        if WIN.foreground_pid() != foreground:
            raise ScenarioFailed("Copy takes no focus", {"foreground_pid": WIN.foreground_pid()})
        return WIN.clipboard_text() or ""

    code = copy("code")  # held in memory only, never printed
    if not re.fullmatch(r"[0-9]{6}", code):
        raise ScenarioFailed("the clipboard holds six digits", {"length": len(code)})
    mcp = copy("mcp")
    status, reply = pair_request(run, code)
    if status != 200 or reply.get("mcp") != mcp:
        raise ScenarioFailed("the copied code pairs and the copied URL is its mcp",
                             {"status": status, "mcp_matches": reply.get("mcp") == mcp})
    run.step("ok copied code paired; copied MCP URL matched")

    open_pairing_card(run)
    code = copy("code")
    run.click("system-card/close")
    run.expect("x closes the card", lambda st: st.get("system_card") is None
               or st["system_card"]["kind"] != "pairing")
    status, reply = pair_request(run, code)
    if status != 403 or reply.get("code") != "PAIRING_CLOSED":
        raise ScenarioFailed("a closed code answers PAIRING_CLOSED", {"status": status, "code": reply.get("code")})
    if WIN.foreground_pid() != foreground:
        raise ScenarioFailed("x takes no focus", {"foreground_pid": WIN.foreground_pid()})
    run.snapshot("pairing-card-copy.closed")
    if items := run.inputs(wait_ms=250):
        raise ScenarioFailed("the pairing card queues no agent input", {"items": items})


def scenario_card_reply(run: Run) -> None:
    """R11.2 S1 + hud-ljhku.18: wrapped reply grows 1->4 rows, caps at 4, submits once."""
    key, action = "gesture-card-reply", "use-database"
    part1 = "use the staging DB "
    part2 = "and verify every migration runs cleanly across all four shards before promoting traffic "
    part3 = "with rollback checkpoints enabled for every replica and zero dropped writes during cutover"
    full_text = part1 + part2 + part3
    open_card(run, key, actions=[{"label": "Other…", "reply": action}])
    run.click(f"zone:notification-area/{key}/0")
    opened = run.expect("inline reply field is drawn", lambda st: (
        (card := notification_entry(st, key)) and card.get("reply_field")
    ))
    card0 = notification_entry(opened, key)
    h1 = card0["reply_field"]["h"]
    btn_y = card0["actions"][0]["rect"]["y"]
    run.type(part1)
    run.type(part2)
    grown = run.expect("wrapped reply grows while Reply button stays put", lambda st: (
        (card := notification_entry(st, key))
        and (rf := card.get("reply_field"))
        and rf["h"] > h1 + 8.0
        and abs(card["actions"][0]["rect"]["y"] - btn_y) < 1.0
    ))
    h_mid = notification_entry(grown, key)["reply_field"]["h"]
    run.type(part3)
    capped = run.expect("wrapped reply caps at 4 visible rows", lambda st: (
        (card := notification_entry(st, key))
        and (rf := card.get("reply_field"))
        and rf["h"] >= h_mid
        and rf["h"] <= h1 * 4.0 + 1.0
        and abs(card["actions"][0]["rect"]["y"] - btn_y) < 1.0
    ))
    h_cap = notification_entry(capped, key)["reply_field"]["h"]
    run.step(f"ok card reply wrapped height {h1:.1f} -> {h_mid:.1f} -> {h_cap:.1f} px")
    if items := run.inputs():
        raise ScenarioFailed("typing does not publish draft text", {"items": items})
    run.snapshot("card-reply.draft")
    run.key("Return")
    take_card_answer(run, key, action, reply_text=full_text)


def scenario_card_reveal(run: Run) -> None:
    """hud-ljhku.8 R8.3: hover reveals a cut body, Tab reveals a cut label."""
    key, zone = "gesture-card-reveal", "zone:notification-area"
    portal = "portal:gesture-reveal-focus"
    open_portal(run, portal, "Reveal focus", count=2)
    run.click(f"{portal}/composer")
    run.expect("composer focused", on(portal, lambda p: p["focus"] == "composer"))
    run.glide(1, 1)
    run.publish(zone, key=key, ttl_ms=0, content={
        "body": "The full deployment result is visible on hover. " * 35,
        "actions": [{"label": "Inspect the deployment details " * 18, "callback_id": "inspect"}],
    })

    def card(status: dict) -> dict:
        return notification_entry(status, key) or {}

    def reveal(status: dict) -> dict:
        return card(status).get("reveal") or {}

    ready = run.expect("the renderer marks the body and label as cut", lambda st: (
        {source["field"] for source in card(st).get("reveal_sources", [])} == {"body", 0}
    ))
    original = card(ready)
    body = next(source["rect"] for source in original["reveal_sources"] if source["field"] == "body")
    run.glide(int(body["x"] + body["w"] / 2), int(body["y"] + body["h"] / 2))
    hovered = run.expect("hover reveals the full body without moving the card", lambda st: (
        reveal(st).get("field") == "body" and card(st)["rect"] == original["rect"]
        and card(st)["actions"][0]["rect"] == original["actions"][0]["rect"]
    ))
    run.snapshot("card-reveal.hover")
    panel = reveal(hovered)["rect"]
    run.glide(int(panel["x"] + panel["w"] / 2), int(panel["y"] + panel["h"] / 2))
    run.inj.click(5, repeat=2)
    run.expect("wheel scrolls inside the reveal panel", lambda st: reveal(st).get("scrolled"))
    run.snapshot("card-reveal.scrolled")
    # hud-jm8nq.27: a click the reveal panel swallows must still retire its
    # native receipts, or every later card press faults; pressed below.
    run.click()
    run.glide(1, 1)
    run.expect("leaving closes the body reveal", lambda st: not reveal(st))

    tab_to_card_action(run, portal, key, 0)
    run.expect("the focused action label reveals", lambda st: reveal(st).get("field") == 0)
    run.snapshot("card-reveal.keyboard")
    run.key("Escape")
    run.expect("the reveal closes", lambda st: not reveal(st))
    run.observe_for("Esc closes the reveal while focus stays", lambda st: (
        not reveal(st) and card(st).get("focus") == 0
    ), 0.3)
    run.key("Escape")
    run.click(f"{zone}/{key}/0")
    take_card_answer(run, key, "inspect")

    run.publish(zone, key=key, ttl_ms=0, content={"body": "Fits"})
    fit = run.expect("the replacement fits", lambda st: card(st) and not card(st).get("reveal_sources"))
    bounds = card(fit)["rect"]
    run.glide(int(bounds["x"] + bounds["w"] / 2), int(bounds["y"] + bounds["h"] / 2))
    run.observe_for("fitting text never opens a reveal", lambda st: not reveal(st), 0.35)


def scenario_stack_trim(run: Run) -> None:
    """hud-ljhku.5 R5.2/R5.3: six cards, one an unanswered question; the question is kept.

    The trim spares the question and removes the oldest status card, whose
    publisher gets one displaced receipt. The kept question must remain
    visible and answerable during the burst, while the newer cards are
    still in the full stack at the production zone height.
    """
    question = "gesture-trim-question"
    open_card(run, question)
    statuses = [f"gesture-trim-s{i}" for i in range(5)]
    for key in statuses:
        run.publish("zone:notification-area", key=key, ttl_ms=0,
                    content={"body": f"Status {key[-1]}"})
    items = run.take(1)
    if [(i.get("kind"), i.get("key"), i.get("s")) for i in items] != \
            [("displaced", statuses[0], "zone:notification-area")]:
        raise ScenarioFailed("one displaced receipt, for the oldest status card",
                             {"items": items, "status": run.status()})
    run.expect("kept question visible in the full stack", lambda s: bool(
        (card := notification_entry(s, question)) and card["state"] != "exiting"
        and notification_entry(s, statuses[0]) is None))
    run.settle()
    run.click(f"zone:notification-area/{question}/0")
    take_card_answer(run, question, f"{question}-first")
    for key in statuses[1:]:
        is_error, reply = run.smoke.call("hud_clear", {"surface": "zone:notification-area", "key": key})
        if is_error:
            raise ScenarioFailed(f"hud_clear {key} refused", {"code": reply.get("code")})


def regain_owned_foreground(run: Run, what: str, timeout_s: float) -> None:
    """After a real link handoff, ShellExecute may have foregrounded a browser.
    Regain only the owned HUD, without injecting; the normal guard still runs
    before every later SendInput. Only link scenarios use this, never a
    focus-preservation assertion."""
    if run.injector != "sendinput":
        return
    if run.status().get("pid") != run.pid:
        raise Refused(f"owned HUD changed: {what}")

    def foreground():
        if WIN.foreground_pid() != run.pid:
            WIN.bring_to_front(run.pid)
        return WIN.foreground_pid() == run.pid, WIN.foreground_pid()
    wait_until(foreground, what=what, timeout_s=timeout_s, interval_s=0.02)


def expect_link_feedback(run: Run) -> None:
    """R3.2: a counted press says "Opening…" then "Opened". Off Windows the
    handoff succeeds at once, so "opening" may already have passed."""
    run.expect("the pressed link reports its handoff",
               lambda s: s["link_feedback"] in ("opening", "opened"), timeout_s=1.0, interval_s=0.02)
    run.expect("then says it opened", lambda s: s["link_feedback"] == "opened",
               timeout_s=1.0, interval_s=0.02)


def press_hosted_card_link(run: Run, key: str, label: str, point: tuple[int, int],
                           *, deadline: float, press: str) -> float:
    """Rearm the original press under an absolute deadline, with one native button submission."""
    if os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        raise Refused("card link rearm requires a disposable GitHub-hosted runner")
    pid = run.pid
    surface = "zone:notification-area"
    target = f"{surface}/{key}/0"
    last: dict = {}

    point_step = f"owned HUD at the card link point before {press}"

    def point_details() -> dict:
        return {
            "intended_point": list(point), "owned_hud_pid": pid, "card_link_point": last,
            **foreign_link_point_details(last.get("at_point"), pid),
        }

    def unavailable() -> ScenarioFailed:
        return ScenarioFailed(point_step, point_details())

    def confirm_card() -> None:
        if time.monotonic() >= deadline:
            raise unavailable()
        status = run.status()
        check_windows_hud(github_actions=os.environ.get("GITHUB_ACTIONS"),
                          owned_hud_pid=pid if pid and run.pid == pid and pid_alive(pid) else None,
                          status_pid=status.get("pid"), url=run.smoke.url)
        cards = [card for card in status.get("notifications") or []
                 if card.get("s") == surface and card.get("key") == key and card.get("state") != "exiting"]
        card = cards[0] if len(cards) == 1 else {}
        actions = card.get("actions") or []
        try:
            current = resolve_target(status, target)
        except LookupError:
            current = None
        if (card.get("guarded") or len(actions) != 1 or actions[0].get("kind") != "url"
                or actions[0].get("label") != label or current != point):
            raise ScenarioFailed(f"same card link action before {press}", {
                "target": target, "intended_point": list(point), "current_point": current,
                "guarded": card.get("guarded"),
            })
        if time.monotonic() >= deadline:
            raise unavailable()

    def observe() -> dict:
        return {"at_point": WIN.window_at(point), "foreground": WIN.foreground_identity()}

    confirm_card()
    hwnd = WIN.fullscreen_window(pid)
    if hwnd is None:
        raise ScenarioFailed(f"unique owned fullscreen HUD before {press}", {"owned_hud_pid": pid})
    identity = {"hwnd": hwnd, "pid": pid}
    owned = {"at_point": identity, "foreground": identity}

    def wait_for_target() -> None:
        nonlocal last
        stable = 0
        requested = None
        while time.monotonic() < deadline:
            last = observe()
            if last == owned:
                stable += 1
                if stable == 2:
                    return
                requested = None
            else:
                stable = 0
                if last != requested:
                    confirm_card()
                    if WIN.fullscreen_window(pid) != hwnd:
                        raise ScenarioFailed(f"same owned fullscreen HUD before {press}", {
                            "owned_window": identity, "card_link_point": last,
                        })
                    if operation := WIN.rearm_link_window(hwnd, pid, point, deadline=deadline):
                        run.timeline.append({
                            "t": round(time.monotonic(), 3), "step": f"card link {press} requested {operation}",
                            "owned_window": identity, "intended_point": list(point), "card_link_point": last,
                        })
                        requested = last
            time.sleep(max(0, min(0.02, deadline - time.monotonic())))
        raise unavailable()

    def confirm_input(phase: str) -> None:
        nonlocal last
        confirm_card()
        last = observe()
        if time.monotonic() >= deadline:
            raise unavailable()
        if last != owned:
            raise LinkTargetLost(phase, point_step, point_details())

    while True:
        wait_for_target()
        operation = "move"
        try:
            # Readiness is sampled at the intended pixel before any pointer movement.
            if not cursor_at_link(WIN.click_target_snapshot()["cursor"], point):
                run.inj.move_abs(*point, before_send=lambda: confirm_input("move mapped point"))
            operation = "button"
            pressed = time.monotonic()
            run.click_link(point, confirm=lambda: confirm_input("button mapped point"), hwnd=hwnd, deadline=deadline)
        except (ForeignForeground, LinkTargetLost) as refusal:
            # Both refusals originate from guards before the native call.
            phase, observed = ((refusal.phase, refusal.last) if isinstance(refusal, LinkTargetLost)
                               else (f"{operation} foreground guard", {"foreground_pid": refusal.pid}))
            run.timeline.append({
                "t": round(time.monotonic(), 3), "step": f"card link {press} pre-submission ownership lost",
                "guard_phase": phase, "observed": observed,
            })
        else:
            break
    receipt = run.inj.calls[-1]
    if 0 < receipt["sent"] < receipt["requested"]:
        raise PartialButtonBatch(f"partial native button batch for the card link {press}")
    if receipt["sent"] != receipt["requested"]:
        raise ScenarioFailed(f"complete native input for the card link {press}", {"sendinput": receipt})
    return pressed


def primary_window_state(status: dict | None) -> dict | None:
    if not isinstance(status, dict):
        return None
    displays = status.get("displays")
    if not isinstance(displays, list) or not displays:
        return None
    primary = next((d for d in displays if isinstance(d, dict) and d.get("primary")),
                   displays[0] if isinstance(displays[0], dict) else None)
    state = primary.get("window_state") if isinstance(primary, dict) else None
    return state if isinstance(state, dict) else None


def last_link_before_send_hwnd(run: Run) -> int | None:
    for entry in reversed(run.timeline):
        if isinstance(entry, dict) and entry.get("step") == "link click target before SendInput":
            before = entry.get("click_target_before_send")
            at_cursor = before.get("at_cursor") if isinstance(before, dict) else None
            hwnd = at_cursor.get("hwnd") if isinstance(at_cursor, dict) else None
            if isinstance(hwnd, int) and not isinstance(hwnd, bool):
                return hwnd
            return None
    return None


def classify_hosted_link_post_press(run: Run, point: tuple[int, int], *,
                                    expected_hwnd: int | None = None) -> dict:
    """Read-only post-press target ownership classification after a missed hosted link launch.

    Samples physical target ownership and HUD window_state without injecting input or
    retrying the press, distinguishing async browser Z-order theft from a HUD click
    handling failure while preserving the T13 single-submission invariant.
    """
    pid = run.pid
    window_state = None
    try:
        window_state = primary_window_state(run.status())
    except (RequestFailure, OSError, ValueError):
        window_state = None

    receipt: dict = {
        "intended_point": list(point),
        "owned_hud_pid": pid,
        "window_state": window_state,
    }
    if expected_hwnd is not None:
        receipt["expected_hwnd"] = expected_hwnd

    below_normal = isinstance(window_state, dict) and window_state.get("below_normal") is True
    if WIN is None:
        receipt["post_press_observation_error"] = "RuntimeError: Win32 input helper unavailable"
        receipt["post_press_classification"] = (
            "foreign_z_order_theft" if below_normal else "observation_unavailable"
        )
        return receipt

    try:
        observed = WIN.click_target_snapshot()
        at_point = WIN.window_at(point)
    except OSError as err:
        receipt["post_press_observation_error"] = f"{type(err).__name__}: {err}"
        receipt["post_press_classification"] = (
            "foreign_z_order_theft" if below_normal else "observation_unavailable"
        )
        return receipt

    at_cursor = observed.get("at_cursor")
    foreground = observed.get("foreground")
    cursor = observed.get("cursor")
    receipt["click_target_after_send"] = {**observed, "at_point": at_point}

    foreign_at_point = at_point is not None and at_point.get("pid") != pid
    foreign_at_cursor = at_cursor is not None and at_cursor.get("pid") != pid
    foreign_foreground = foreground is not None and foreground.get("pid") != pid
    cursor_moved = not cursor_at_link(cursor, point)
    missing_handle = at_point is None or at_cursor is None or foreground is None
    hwnd_changed = expected_hwnd is not None and any(
        owner is not None and owner.get("pid") == pid and owner.get("hwnd") != expected_hwnd
        for owner in (at_point, at_cursor, foreground)
    )

    point_owner = at_point if foreign_at_point else (at_cursor if foreign_at_cursor else None)
    point_details = foreign_link_point_details(point_owner, pid).get("point_owner_details") if point_owner else None
    if point_details:
        receipt["point_owner_details"] = point_details
    if foreign_foreground:
        if foreground == point_owner:
            if point_details:
                receipt["foreground_owner_details"] = point_details
        else:
            fg_details = foreign_link_point_details(foreground, pid).get("point_owner_details")
            if fg_details:
                receipt["foreground_owner_details"] = fg_details

    if foreign_at_point or foreign_at_cursor or foreign_foreground or below_normal:
        classification = "foreign_z_order_theft"
    elif cursor_moved or missing_handle or hwnd_changed:
        classification = "target_changed_after_send"
    else:
        classification = "owned_target_unchanged"
    receipt["post_press_classification"] = classification
    return receipt


def scenario_card_link(run: Run) -> None:
    """R14.2 S4/S5: one real link handoff; same action within 2s is refused, with no input."""
    key = "gesture-card-link"
    label = "Open test page"
    target = f"zone:notification-area/{key}/0"
    hosted = run.injector == "sendinput"
    open_card(run, key, actions=[{"label": label, "url": "https://example.invalid/"}], park_pointer=not hosted)
    if hosted:
        status = run.expect("card link clear of its publication press guard", lambda s: bool(
            (card := notification_entry(s, key)) and not card.get("guarded")))
    else:
        status = run.status()
    before = status["link_launches"]
    if hosted:
        # The preceding portal scenario can still be bringing up its browser.
        point = resolve_target(status, target)
        first = press_hosted_card_link(run, key, label, point, deadline=time.monotonic() + 2.0, press="first press")
    else:
        point = run.point(target)
        first = time.monotonic()
        run.click_link(point)
    try:
        run.expect("one accepted link launch", lambda s: s["link_launches"] == before + 1,
                   timeout_s=1.0, interval_s=0.02)
    except ScenarioFailed as failure:
        if hosted:
            try:
                receipt = classify_hosted_link_post_press(
                    run, point, expected_hwnd=last_link_before_send_hwnd(run))
                run.timeline.append({
                    "t": round(time.monotonic(), 3),
                    "step": "link click target after failed launch",
                    **receipt,
                })
            except Exception as err:  # noqa: BLE001 - preserve the original scenario failure
                receipt = {
                    "intended_point": list(point),
                    "owned_hud_pid": run.pid,
                    "post_press_classification": "observation_unavailable",
                    "post_press_observation_error": f"{type(err).__name__}: {err}",
                }
            last = dict(failure.last) if isinstance(failure.last, dict) else {"last": failure.last}
            last.update(receipt)
            raise ScenarioFailed(failure.step, last) from None
        raise
    expect_link_feedback(run)
    if hosted:
        press_hosted_card_link(run, key, label, point, deadline=first + 1.8, press="second press")
    else:
        run.click_link(point)
    second = time.monotonic()
    if second - first >= 2.0:
        raise ScenarioFailed("second link press must occur within 2s", {"seconds": second - first, "status": run.status()})
    run.step(f"same link pressed again after {second - first:.3f}s")
    run.observe_for("link rate limit", lambda s: s["link_launches"] == before + 1
                    and notification_entry(s, key) is not None, 0.3)
    if items := run.inputs():
        raise ScenarioFailed("links create no hud_input item", {"items": items, "status": run.status()})


def scenario_portal_reading(run: Run) -> None:
    """hud-ljhku.2: OUTPUT links open on release, drags select, Ctrl+C copies, cursors follow."""
    s = "portal:g-reading"
    words = " ".join(["words"] * 4)
    content = (f"[alpha {words}](https://a.example.invalid/)\n"
               f"[bravo {words}](https://b.example.invalid/)\n"
               f"Line three {words}\nLine four {words}\nLine five {words}")
    run.publish(s, key="reading", content=content, ttl_ms=0)

    def reading_layout() -> tuple[dict, tuple[int, int]]:
        run.settle()
        shown = run.expect(f"{s} shows its text", on(s, lambda p: p["output"]["at_tail"]
                           and first_line(p) is not None
                           and (p["output"]["last_visible_line"] or "").startswith("Line five")))
        return portal_entry(shown, s), resolve_target(shown, f"{s}/composer")

    portal, composer = reading_layout()
    # The drawer retains geometry across conversations. Earlier drag and
    # resize gestures can leave both links above the visible window.
    if not (first_line(portal) or "").startswith("alpha"):
        run.click(f"{s}/composer")
        run.expect("composer focused for viewport adjustment", on(s, lambda p: p["focus"] == "composer"))
        while not (first_line(portal) or "").startswith("alpha"):
            height = portal["rect"]["h"]
            run.key("ctrl+equal")
            run.expect("grow the reading viewport", on(s, lambda p: p["rect"]["h"] > height))
            portal, composer = reading_layout()
        run.key("Escape")
        run.expect("leave the composer before reading", on(s, lambda p: p["focus"] != "composer"))
    out = {k: round(v) for k, v in portal["panes"]["output"].items()}
    x = out["x"] + 30

    def at(y: int) -> dict:
        # The scene can report hover before the UI mirror catches up.
        # Composer has its own I-beam. Only over OUTPUT does the applied
        # cursor agree with the reading cursor in the same mirror.
        run.glide(*composer)
        run.expect("pointer enters composer",
                   lambda st: st["cursor"] == "ibeam" and (p := portal_entry(st, s))["hover"] == "composer"
                   and p["cursor"] == "arrow" and p["link_hint"] is None, interval_s=0.01)
        run.glide(x, y)
        entered = run.expect("pointer returns to output",
                             lambda st: (p := portal_entry(st, s))["hover"] == "none" and st["cursor"] == p["cursor"],
                             interval_s=0.01)
        return portal_entry(entered, s)

    # Find each link row from the reported hint alone (no layout guessing).
    rows: dict[str, int] = {}
    for y in range(out["y"] + 2, out["y"] + min(out["h"], 240), 2):
        hint = at(y)["link_hint"]
        if hint and hint not in rows:
            rows[hint] = y
        if len(rows) == 2 and hint is None:
            break
    a, b = rows.get("a.example.invalid"), rows.get("b.example.invalid")
    if a is None or b is None:
        raise ScenarioFailed("hover finds both links by their host hint", {"rows": rows, "portal": run.portal(s)})
    pitch = b - a
    a, b = a + pitch // 2 - 1, b + pitch // 2 - 1  # row centres
    run.glide(x, b)
    run.expect("hand cursor and host hint over a link (R2.1 S8, R2.4 S1)",
               on(s, lambda p: p["cursor"] == "hand" and p["link_hint"] == "b.example.invalid"))
    text_y = b + pitch  # "Line three"
    run.glide(x, text_y)
    run.expect("I-beam over text, no hint", on(s, lambda p: p["cursor"] == "ibeam" and p["link_hint"] is None))
    run.glide(out["x"] + out["w"] - 6, text_y)
    run.expect("arrow over blank OUTPUT", on(s, lambda p: p["cursor"] == "arrow"))

    launches = run.status()["link_launches"]
    run.drag((x, a), (x + 120, a))
    run.expect("a press-drag on a link selects (R2.1 S2)", on(s, lambda p: p["selection_chars"] > 0))
    run.observe_for("and launches nothing", lambda st: st["link_launches"] == launches, 0.3)
    run.key("Escape")
    run.expect("Esc clears the selection (R2.2 S4)", on(s, lambda p: p["selection_chars"] == 0))

    writes = run.status()["clipboard_writes"]
    time.sleep(0.7)
    run.drag((x, text_y), (x + 60, text_y + 2 * pitch))
    selected = run.expect("a three-line drag selects (R2.2 S1)",
                          on(s, lambda p: p["selection_chars"] > len("Line three ")))
    run.key("ctrl+c")
    run.expect("Ctrl+C writes the clipboard once with the selection kept",
               lambda st: st["clipboard_writes"] == writes + 1
               and portal_entry(st, s)["selection_chars"] == portal_entry(selected, s)["selection_chars"])
    if WINDOWS:  # tier W: the real clipboard holds the selected plain text
        text = (WIN.clipboard_text() or "").replace("\r\n", "\n")  # CF_UNICODETEXT is CRLF
        if not ("\nLine four words words words words\n" in text and len(text) == portal_entry(selected, s)["selection_chars"]):
            raise ScenarioFailed("the clipboard holds the three selected lines", {"chars": len(text)})
    run.key("Escape")
    run.expect("selection cleared", on(s, lambda p: p["selection_chars"] == 0))

    # hud-ohgc9.8: replace with a single transcript unit longer than one viewport
    # to check edge-drag scroll, double-click word drag, click-wheel-Shift+click
    # span, and Ctrl+A full copy without turn separators.
    extra_lines = [f"Line {i:03d} words words" for i in range(6, 126)]
    run.publish(s, key="reading", content=content + "\n" + "\n".join(extra_lines), ttl_ms=0)
    run.expect("long transcript settles at the tail",
               on(s, lambda p: p["output"]["at_tail"]
                  and (p["output"]["last_visible_line"] or "").startswith("Line 125")))
    run.settle()
    before_first = run.portal(s)["output"]["first_visible_line"]
    # Hold half a line above the top edge (~20 lines/s over ~100 scrollable
    # lines) so slow CI VMs cannot reach line 0 before the growth check samples.
    above_y = max(2, out["y"] - max(2, pitch // 2))
    try:
        run.drag((x, out["y"] + out["h"] - pitch), (x, above_y), release=False)
        moved = run.expect("edge drag scrolls OUTPUT up and selects (R8.1 S1)",
                           on(s, lambda p: p["output"]["first_visible_line"] != before_first
                              and p["selection_chars"] > 0))
        chars_mid = portal_entry(moved, s)["selection_chars"]
        run.expect("holding above the edge keeps growing the selection",
                   on(s, lambda p: p["selection_chars"] > chars_mid))
    finally:
        run.inj.button(False)
    run.step("edge drag release")
    run.settle()
    held = run.portal(s)
    held_first, held_chars = held["output"]["first_visible_line"], held["selection_chars"]
    run.observe_for("release stops edge scroll and keeps selection (R8.1 S2/S4)",
                    on(s, lambda p: p["output"]["first_visible_line"] == held_first
                       and p["selection_chars"] == held_chars), 0.25)
    # Clear the edge-drag selection first (it began at tail, so clearing resumes
    # tail), then Home returns to alpha while the portal tile holds reading focus.
    run.key("Escape")
    run.expect("edge-drag selection cleared", on(s, lambda p: p["selection_chars"] == 0))
    run.key("Home")
    run.expect("Home returns to alpha after edge drag",
               on(s, lambda p: (p["output"]["first_visible_line"] or "").startswith("alpha")))

    # R8.3 S1: double-click drag on "Line three words words words words" selects whole words.
    line3 = f"Line three {words}"
    whole_word_spans = {
        len(line3[m.start():n.end()])
        for m in re.finditer(r"\w+", line3)
        for n in re.finditer(r"\w+", line3)
        if n.start() > m.start()
    }
    time.sleep(0.7)
    run.glide(x, text_y)
    run.inj.click()
    time.sleep(0.05)
    try:
        run.inj.button(True)
        word_hit = run.expect("double-click selects one word",
                              on(s, lambda p: p["selection_chars"] in {len("Line"), len("three"), len("words")}))
        word_len = portal_entry(word_hit, s)["selection_chars"]
        for i in range(1, 9):
            run.inj.move_abs(x + 140 * i // 8, text_y)
            time.sleep(0.015)
    finally:
        run.inj.button(False)
    run.step("double-click word drag")
    run.expect("double-click drag extends by whole words (R8.3 S1)",
               on(s, lambda p: p["selection_chars"] > word_len and p["selection_chars"] in whole_word_spans))
    run.key("Escape")
    run.expect("word-drag selection cleared", on(s, lambda p: p["selection_chars"] == 0))

    # R8.2 S2-S4: plain click at top, wheel down past it, Shift+click selects across unseen text;
    # Shift+click backwards on a link extends without opening the link.
    time.sleep(0.7)
    run.glide(x, text_y)
    run.click()
    run.expect("plain click leaves no selection", on(s, lambda p: p["selection_chars"] == 0))
    run.wheel(f"{s}/output", -8)
    run.expect("wheel moved past Line three",
               on(s, lambda p: not (p["output"]["first_visible_line"] or "").startswith(("alpha", "bravo", "Line three"))))
    run.shift_click((x, out["y"] + out["h"] - pitch))
    span_st = run.expect("click-wheel-Shift+click selects across off-screen lines (R8.2 S2)",
                         on(s, lambda p: p["selection_chars"] > 300))
    span_chars = portal_entry(span_st, s)["selection_chars"]
    # R4.2 needs a transcript longer than one viewport. Each key must
    # actually move the window and preserve the off-screen selection.
    def at_start(p: dict) -> bool:
        return ((first_line(p) or "").startswith("alpha") and not p["output"]["at_tail"]
                and p["selection_chars"] == span_chars)

    run.key("Home")
    run.expect("Home returns to alpha with Shift+click selection kept", on(s, at_start))
    run.key("End")
    run.expect("End reaches the tail with selection kept",
               on(s, lambda p: p["output"]["at_tail"]
                  and (p["output"]["last_visible_line"] or "").startswith("Line 125")
                  and p["selection_chars"] == span_chars))
    run.key("Home")
    run.expect("Home returns to alpha for the backwards selection", on(s, at_start))
    run.settle()
    run.shift_click((x, a))
    run.expect("Shift+click on link extends backwards without opening (R8.2 S3/S4)",
               lambda st: st["link_launches"] == launches
               and 0 < portal_entry(st, s)["selection_chars"] < span_chars)

    # R8.4 S1: Ctrl+A selects all retained OUTPUT; Ctrl+C copies it verbatim.
    expected_full_text = "\n".join([
        f"alpha {words}", f"bravo {words}",
        f"Line three {words}", f"Line four {words}", f"Line five {words}",
        *extra_lines,
    ])
    expected_full_len = len(expected_full_text)
    run.expect("writing caret settled before Ctrl+A",
               on(s, lambda p: p["output"]["writing_caret"] is False))
    writes_all = run.status()["clipboard_writes"]
    run.key("ctrl+a")
    run.expect("Ctrl+A selects all retained OUTPUT (R8.4 S1)",
               on(s, lambda p: p["selection_chars"] == expected_full_len))
    run.key("ctrl+c")
    run.expect("Ctrl+C writes full retained OUTPUT",
               lambda st: st["clipboard_writes"] == writes_all + 1
               and portal_entry(st, s)["selection_chars"] == expected_full_len)
    if WINDOWS:
        full_clip = (WIN.clipboard_text() or "").replace("\r\n", "\n")
        if full_clip != expected_full_text:
            raise ScenarioFailed("Ctrl+A + Ctrl+C clipboard holds full retained OUTPUT",
                                 {"got_len": len(full_clip), "expected_len": expected_full_len})
    run.key("Escape")
    run.expect("select-all cleared before link clicks", on(s, lambda p: p["selection_chars"] == 0))

    # Real link handoffs follow the other portal input. A browser can take
    # the foreground after the handoff has returned.
    time.sleep(0.7)  # past the double-click interval
    run.glide(x, a)
    run.mark()
    run.click_link((x, a))
    run.expect("a link click launches once (R2.1 S1)", lambda st: st["link_launches"] == launches + 1)
    expect_link_feedback(run)
    time.sleep(0.7)
    regain_owned_foreground(run, "owned HUD foreground before the link double-click", 1.0)
    run.glide(x, b)
    run.mark()
    run.click_link((x, b), repeat=2)
    run.expect("a link double-click launches once and selects nothing (R2.1 S3)",
               lambda st: st["link_launches"] == launches + 2 and portal_entry(st, s)["selection_chars"] == 0)
    run.settle()
    expect_link_feedback(run)
    if items := run.inputs():
        raise ScenarioFailed("OUTPUT reading creates no hud_input item", {"items": items})


def scenario_widget_hover(run: Run) -> None:
    """R14.2 S6: status and gauge declared targets reveal after dwell and hide on leave."""
    for surface, params in [
        ("widget:main-status", {"status": "online", "reason": "Owned hover check"}),
        ("widget:main-gauge", {"level": 0.25, "label": "CPU", "readout": "25/100 (25%)", "severity": "info"}),
    ]:
        run.publish(surface, ttl_ms=0, params=params)
        ready = run.expect(f"{surface} rendered with its hover target",
                           lambda s: (widget_entry(s, surface) or {}).get("hover_target"))
        rect = widget_entry(ready, surface)["rect"]
        # Status has a non-hover caption in its quad. The gauge's trigger is
        # the whole card, so leave its reported box instead of guessing pixels.
        outside = (round(rect["x"] + 1), round(rect["y"] + rect["h"] - 1))
        if surface == "widget:main-gauge":
            outside = (round(rect["x"] - 4), round(rect["y"] + rect["h"] + 4))
        run.glide(*outside)
        run.expect(f"{surface} tooltip initially hidden", lambda s: not widget_entry(s, surface)["tooltip_visible"])
        run.point(f"{surface}/hover")
        run.expect(f"{surface} tooltip after 180ms dwell", lambda s: widget_entry(s, surface)["tooltip_visible"])
        run.glide(*outside)
        run.expect(f"{surface} tooltip hidden on leave", lambda s: not widget_entry(s, surface)["tooltip_visible"])


def shrink(run: Run, s: str, times: int = 4) -> dict:
    run.click(f"{s}/composer")
    run.expect("composer focused", on(s, lambda p: p["focus"] == "composer"))
    before = run.portal(s)["rect"]
    for _ in range(times):
        run.key("ctrl+minus")
    run.expect("Ctrl+- shrinks the portal",
               on(s, lambda p: p["rect"]["w"] < before["w"] or p["rect"]["h"] < before["h"]))
    # The first shrink can show before the later presses land; return only
    # once they all have, so the caller's next resize starts from rest.
    return run.settle()


def scenario_drag_alignment(run: Run) -> None:
    """8. After a header drag the composer's hit region moves with its pixels."""
    s = "portal:g-drag"
    open_portal(run, s, "d", count=10, expects_reply=True)
    shrink(run, s)
    run.settle()
    status = run.scene()
    before = portal_entry(status, s)
    hx, hy = resolve_target(status, f"{s}/header")
    run.drag((hx, hy), (hx + 120, hy + 60))
    # The drag threshold takes the first few pixels; the rest moves the portal.
    run.expect("header drag moves the portal",
               on(s, lambda p: p["rect"]["x"] - before["rect"]["x"] >= 100 and p["rect"]["y"] - before["rect"]["y"] >= 40))
    moved = portal_entry(run.settle(), s)
    dx, dy = moved["rect"]["x"] - before["rect"]["x"], moved["rect"]["y"] - before["rect"]["y"]
    composer = moved["panes"]["composer"]
    if (composer["x"] - before["panes"]["composer"]["x"], composer["y"] - before["panes"]["composer"]["y"]) != (dx, dy):
        raise ScenarioFailed("composer rect moved with the portal", {"before": before["panes"], "after": moved["panes"]})
    # Just inside the old composer's top-left, now outside the moved one.
    # Hover the moved composer first, so the old spot's "none" is a change.
    run.point(f"{s}/composer")
    run.expect("the moved composer hovers", on(s, lambda p: p["hover"] == "composer"))
    old = before["panes"]["composer"]
    run.glide(int(old["x"]) + 4, int(old["y"]) + 4)
    run.expect("old composer location no longer hovers it", on(s, lambda p: p["hover"] == "none"))
    run.point(f"{s}/composer")
    run.click()
    run.type("moved")
    run.expect("the moved composer takes typing", on(s, lambda p: p["focus"] == "composer" and p["input"]["draft_chars"] == 5))


def scenario_drag_release(run: Run) -> None:
    """9. The portal follows a held drag and drops on the real mouse-up."""
    s = "portal:g-drop"
    open_portal(run, s, "r", count=10, expects_reply=True)
    shrink(run, s)
    run.settle()
    status = run.scene()
    rect = portal_entry(status, s)["rect"]
    hx, hy = resolve_target(status, f"{s}/header")
    run.drag((hx, hy), (hx + 100, hy + 40), release=False)
    run.expect("follows while held", on(s, lambda p: p["rect"]["x"] - rect["x"] >= 80))
    run.inj.button(False)
    run.step("mouse-up")
    run.settle()
    dropped = run.portal(s)["rect"]
    run.inj.move_abs(hx + 300, hy + 140)
    run.step("move after release")
    # A drag still held would carry the portal along; hovering its composer
    # proves the move was handled.
    run.point(f"{s}/composer")
    run.expect("stays dropped after release", on(s, lambda p: p["rect"] == dropped and p["hover"] == "composer"))


def output_background(frame: tuple[int, int, bytes], portal: dict) -> bytes:
    """The transcript background, away from its left lifecycle accent and rounded corners."""
    width, height, rgba = frame
    rect = portal["panes"]["output"]
    x, y = int(rect["x"] + rect["w"] * 0.75), int(rect["y"] + rect["h"] / 2)
    if not (0 <= x < width and 0 <= y < height):
        raise ScenarioFailed("OUTPUT background pixel is on screen", {"rect": rect, "frame": [width, height]})
    at = (y * width + x) * 4
    return rgba[at:at + 4]


def scenario_writing(run: Run) -> None:
    """Writing header and trailing caret appear with fragments, then both clear about two seconds later."""
    s = "portal:g-writing"
    open_portal(run, s, "w", count=5)
    for fragment in ("first fragment", "final fragment"):
        published = time.monotonic()
        run.publish(s, content="\n" + fragment)
        run.expect("the rendered header and caret both show writing",
                   on(s, lambda p: "⋯ writing" in p["header_text"] and p["output"]["writing_caret"] is True),
                   timeout_s=1.0)
        run.snapshot(f"writing.{fragment.split()[0]}")
    # Two seconds is the production quiescence window. Allow one bounded
    # 750ms presentation/observation margin, measured from the final publish.
    remaining = 2.75 - (time.monotonic() - published)
    if remaining <= 0:
        raise ScenarioFailed("writing observation fits the 2.75s deadline", {"elapsed_s": time.monotonic() - published})
    run.expect("both writing cues clear after the final fragment",
               on(s, lambda p: "⋯ writing" not in p["header_text"] and p["output"]["writing_caret"] is False),
               timeout_s=remaining)
    run.step(f"ok writing cleared {time.monotonic() - published:.3f}s after the final publish")
    run.snapshot("writing.cleared")


def scenario_lifecycle(run: Run) -> None:
    """13. Zone TTL/hold, then real portal idle dim/stale, same-id recovery and eventual reap."""
    held = lambda name: next((e.get("held", False) for e in run.smoke.ok("hud_surfaces")["surfaces"] if e["s"] == name), False)  # noqa: E731
    zone = "zone:subtitle"
    run.publish(zone, content="ttl probe", ttl_ms=1500)
    if not held(zone):
        raise ScenarioFailed("published zone is held", {})
    wait_until(lambda: (not held(zone), None), what="zone TTL expiry", timeout_s=SETTLE_S)
    run.step("ok zone expired")
    run.publish(zone, content="hold probe", ttl_ms=1500)
    started = time.monotonic()
    run.smoke.ok("hud_hold", {"surface": zone, "ttl_ms": 4000})
    wait_until(lambda: (not held(zone), None), what="held zone expiry", timeout_s=4 + SETTLE_S)
    lasted = time.monotonic() - started
    if lasted < 3.0:
        raise ScenarioFailed("hud_hold outlives the original TTL", {"lasted_s": round(lasted, 2)})
    run.step(f"ok hold outlived the TTL ({lasted:.1f}s)")
    s = "portal:g-life"
    started = time.monotonic()
    open_portal(run, s, "l", count=5, ttl_ms=None)
    active = run.expect("portal initially active", on(s, lambda p: p["state"] == "Active"))
    bright = output_background(run.frame(), portal_entry(active, s))
    marker = "⊘ disconnected — waiting to reconnect"
    stale = on(s, lambda p: p["state"] == "Degraded" and marker in p["header_text"])
    degraded = run.expect("idle alone degrades the portal and shows the stale marker", stale,
                          timeout_s=35, interval_s=0.2)
    elapsed = time.monotonic() - started
    if elapsed < 29:
        raise ScenarioFailed("degradation follows the normal 30s idle deadline", {"elapsed_s": elapsed})
    run.settle()
    dim = output_background(run.frame(), portal_entry(degraded, s))
    if sum(dim[:3]) >= sum(bright[:3]) or dim[3] != bright[3]:
        raise ScenarioFailed("idle dims the actual OUTPUT background at unchanged opacity",
                             {"active_rgba": list(bright), "degraded_rgba": list(dim)})
    run.step(f"ok idle dim/stale after {elapsed:.3f}s; background {list(bright)} -> {list(dim)}")
    run.snapshot("lifecycle.degraded")
    resumed = time.monotonic()
    reply = run.publish(s, content="\nrecovered")
    if reply.get("reattached"):
        raise ScenarioFailed("idle recovery uses the same live attachment", {"reply": reply})
    recovered = run.expect("same-id publish clears stale and restores Active",
                           on(s, lambda p: p["state"] == "Active" and "disconnected" not in p["header_text"]
                              and (p["output"]["last_visible_line"] or "").startswith("recovered")))
    run.settle()
    recovered_color = output_background(run.frame(), portal_entry(recovered, s))
    if recovered_color != bright:
        raise ScenarioFailed("recovery restores the OUTPUT background", {"active_rgba": list(bright), "recovered_rgba": list(recovered_color)})
    run.snapshot("lifecycle.recovered")
    run.expect("a second unrefreshed idle interval degrades again", stale,
               timeout_s=35, interval_s=0.2)
    run.expect("continued idle reclaims the portal",
               lambda st: isinstance(st.get("portals"), list) and portal_entry(st, s) is None,
               timeout_s=35, interval_s=0.2)
    elapsed = time.monotonic() - resumed
    if elapsed < 59:
        raise ScenarioFailed("reap follows a full idle plus degraded interval", {"elapsed_s": elapsed})
    run.step(f"ok no input/publish/hold refresh: reclaimed {elapsed:.3f}s after recovery")
    run.snapshot("lifecycle.reaped")


def scenario_dismiss(run: Run) -> None:
    """Close hides the drawer until new content arrives on the same attachment."""
    s = "portal:g-dismiss"
    open_portal(run, s, "old", count=5, expects_reply=True)
    run.point(f"{s}/header")
    run.expect("the actual close hit region is exposed", on(s, lambda p: p["panes"]["close"] is not None))
    run.expect_cursor(f"{s}/close", hand=True)
    run.click(f"{s}/close")
    run.expect("the pointer close removes the portal",
               lambda st: isinstance(st.get("portals"), list) and portal_entry(st, s) is None)
    run.snapshot("dismiss.closed")
    reply = run.publish(s, content="new message", expects_reply=True, ttl_ms=0)
    if reply.get("reattached"):
        raise ScenarioFailed("close must preserve the attachment", {"reply": reply})
    run.expect("reopened conversation keeps previous output",
               on(s, lambda p: "old" in (p["output"]["first_visible_line"] or "")
                  and "new message" in (p["output"]["last_visible_line"] or "")))
    run.click(f"{s}/composer")
    run.type("fresh reply")
    run.key("Return")
    if [i.get("text") for i in run.take(1)] != ["fresh reply"]:
        raise ScenarioFailed("the fresh composer's real pointer hit and submit work", {})


def restart_owned(run: Run) -> dict:
    """POST /admin/restart, own the replacement and wait out the old instance."""
    old = run.pid
    if run.mouse_receipts:
        run.mouse_receipts.end_interval()
    status, _, _ = run.smoke.request("POST", "/admin/restart")
    if status != 202:
        raise ScenarioFailed("POST /admin/restart accepted", {"status": status})

    def new_instance():
        try:
            status = run.status()
        except (RequestFailure, AssertionError, ValueError):
            return False, None
        return status.get("pid") != old, status
    status, _ = wait_until(new_instance, what="replacement HUD answers", timeout_s=60, interval_s=0.25)
    run.owned_pids.append(status["pid"])
    run.guard()
    if old == run.hud.pid:
        try:
            run.hud.wait(30)
        except subprocess.TimeoutExpired:
            raise ScenarioFailed("old instance exits", {"pid": old}) from None
    else:
        wait_until(lambda: (not pid_alive(old), old), what="old instance exits", timeout_s=30)
    if run.mouse_receipts:
        run.mouse_receipts.observe(status, run.pid)
    return status


def restart_observation(status: dict, key: str, widget: str) -> dict:
    """Capture comparable state. Only comparison labels enter the report."""
    portal = portal_entry(status, f"portal:{key}")
    assignments = sorted((d["key"], zone) for d in status["displays"] for zone in d["zones"])
    assignments += sorted((z["display"], z["zone"], "unplaced") for z in status["unplaced_zones"])
    return {
        "first line": portal["output"]["first_visible_line"] if portal else None,
        "portal rect": portal["rect"] if portal else None,
        "keyed question": keyed_cards(status, key),
        "widget drawn": (any(w["s"].startswith("widget:dock:")
                             and re.fullmatch(r"gesture-restart( \(\d+\))?", w.get("session") or "")
                             for w in status["widgets"])
                         if widget.startswith("dock:") else widget_entry(status, widget) is not None),
        "zone assignments": assignments or None,
        "safe-mode hotkey": (status.get("safe_mode_hotkey") or {}).get("registered"),
    }


def restart_comparison(before: dict, after: dict) -> dict:
    result = {}
    for name, value in before.items():
        current = after[name]
        if not value:
            result[name] = "unmeasured"
        elif name == "portal rect" and current:
            result[name] = "same" if all(abs(current[k] - v) <= 1 for k, v in value.items()) else "changed"
        else:
            result[name] = "same" if value == current else ("changed" if current else "absent")
    return result


def adapter_scopes(status: dict) -> list[tuple[str, int]]:
    """Include numbered duplicates, excluding unrelated sessions on the same HUD."""
    return [(row["label"], row["holdings"]) for row in status["sessions"]
            if re.fullmatch(r"gesture-restart( \(\d+\))?", row.get("label") or "")]


def check_adapter_scope(status: dict, surfaces: dict, *, recovered: bool) -> None:
    # A fresh scope can see the original adapter's drawings in /admin/status.
    # Only its owner sees these holdings through scoped hud_surfaces.
    scopes = adapter_scopes(status)
    portal = [e.get("state") for e in surfaces["surfaces"] if e["s"] == "portal:g-adapter"]
    zone = entry_held(surfaces, "zone:notification-area")
    gauge = entry_held(surfaces, "widget:main-gauge")
    if (scopes != [("gesture-restart", 3 if recovered else 0)]
            or portal != (["active"] if recovered else [])
            or zone != recovered or gauge != recovered):
        raise ScenarioFailed("one adapter owns the expected holdings",
                             {"scopes": scopes, "portal": portal, "zone": zone, "gauge": gauge})


def scoped_restart(run: Run, unscoped: str) -> None:
    """Measure immediately after reconnect, without replaying any question."""
    label = "gesture-restart"

    def prepare(tool, key, widget, params):
        tool("hud_publish", {"surface": f"portal:{key}", "content": key, "ttl_ms": 0})
        tool("hud_publish", {"surface": "zone:notification-area", "key": key, "ttl_ms": 0,
                             "content": {"body": key, "actions": [{"label": "Choose", "callback_id": key}]}})
        tool("hud_publish", {"surface": widget, "params": params, "ttl_ms": 120_000})

        def ready(status):
            state = restart_observation(status, key, widget)
            return (state["first line"] == key and state["portal rect"]
                    and state["keyed question"] == [["Choose"]] and state["widget drawn"])

        return restart_observation(run.expect(f"{key} fixtures drawn", ready), key, widget)

    def observe(tool, key, widget, before):
        surfaces = tool("hud_surfaces", {})
        if key == "g-adapter":
            check_adapter_scope(run.status(), surfaces, recovered=True)
        elif (not entry_held(surfaces, widget) or not entry_held(surfaces, "zone:notification-area")
              or not any(e["s"] == f"portal:{key}" for e in surfaces["surfaces"])):
            raise ScenarioFailed("restored session owns all three holdings", {})
        inputs = tool("hud_input", {"wait_ms": 0})
        if "restarted" in surfaces or "restarted" in inputs or inputs["items"]:
            raise ScenarioFailed("no loss notice or fabricated answer on restored scope", {})
        shown = run.expect("recovered drawer is presented", on(f"portal:{key}", lambda p: first_line(p) is not None))
        measured = restart_comparison(before, restart_observation(shown, key, widget))
        if any(measured[k] != "same" for k in ("first line", "portal rect", "keyed question", "widget drawn")):
            raise ScenarioFailed("recovery preserves the original drawings", measured)
        return measured

    gauge = "widget:main-gauge"
    dock = "dock:progress-bar"
    with stdio_environment(run, label) as env:
        with stdio_adapter(env) as (proc, tool):
            before = prepare(tool, "g-adapter", gauge, {"level": 0.72, "label": "Fixture"})
            check_adapter_scope(run.status(), tool("hud_surfaces", {}), recovered=True)
            proc.kill()  # SIGKILL skips the normal DELETE /mcp.
            proc.wait(timeout=5)
        with stdio_adapter(env) as (replacement, tool):
            adapter = observe(tool, "g-adapter", gauge, before)
        if replacement.returncode != 0:
            raise ScenarioFailed("recovered adapter exits cleanly", {"returncode": replacement.returncode})
        run.expect("clean exit releases recovered scope", lambda s: not adapter_scopes(s))
        with stdio_adapter(env) as (_, tool):
            fresh = tool("hud_surfaces", {})
            check_adapter_scope(run.status(), fresh, recovered=False)
            if "restarted" in fresh:
                raise ScenarioFailed("clean exit is not a restart", {})
            prepare(tool, "g-runtime", dock, {"progress": 0.45, "label": "Fixture"})
            # A default-sized rectangle would also pass after a fresh attach.
            shrink(run, "portal:g-runtime")
            hx, hy = resolve_target(run.scene(), "portal:g-runtime/header")
            run.drag((hx, hy), (hx + 100, hy + 50))
            before = restart_observation(run.settle(), "g-runtime", dock)
            run.glide(1, 1)
            # The drawer renders only its selected conversation. Keep the
            # measured portal selected and verify the second attachment by scope.
            run.publish(unscoped, content=lines("x", 0, 5), ttl_ms=0)
            surfaces = run.smoke.ok("hud_surfaces")["surfaces"]
            if not any(e["s"] == unscoped and e.get("state") == "active" for e in surfaces):
                raise ScenarioFailed("unscoped portal attached before restart", {})
            restart_owned(run)
            runtime = observe(tool, "g-runtime", dock, before)
            run.click("zone:notification-area/g-runtime/0")
            items = tool("hud_input", {"wait_ms": 3000})["items"]
            if [i.get("action") for i in items] != ["g-runtime"] or run.inputs():
                raise ScenarioFailed("only the restored session receives the callback", {})
            if tool("hud_input", {"ack": [items[0]["id"]], "wait_ms": 0})["items"]:
                raise ScenarioFailed("no duplicate answer after ACK", {})
            # Exercise the fallback independently of successful takeover.
            record = Path(env["HOME"]) / ".config/tze-hud/sessions" / f"{os.getpid()}.json"
            release = urllib.request.Request(run.smoke.url, method="DELETE", headers={
                "Authorization": f"Bearer {run.psk}", "Mcp-Session-Id": json.loads(record.read_text())["session"]})
            with urllib.request.urlopen(release, timeout=5) as response:
                if response.status != 202:
                    raise ScenarioFailed("release restored session", {})
            if tool("hud_surfaces", {}).get("restarted") is not True or "restarted" in tool("hud_input", {}):
                raise ScenarioFailed("lost session reports restart exactly once", {})
        run.expect("restored scope releases on EOF", lambda s: not adapter_scopes(s))

    rows = {k: [adapter[k], runtime[k], "unmeasured"] for k in before}
    columns = ["adapter kill", "HUD restart", "signed update"]
    print(f"{'Immediately after reconnect':28}" + "".join(f"{c:>16}" for c in columns))
    for name, cells in rows.items():
        print(f"{name:28}" + "".join(f"{cell:>16}" for cell in cells))
    run.timeline.append({"step": "restart survival", "t": time.monotonic(), "columns": columns, "rows": rows})


def scenario_restart(run: Run) -> None:
    """14. Restart preserves scoped sessions and discards unscoped content."""
    s = "portal:g-restart"
    if run.injector == "xtest":
        scoped_restart(run, s)
    else:
        open_portal(run, s, "x", count=5)
        # Hosted Windows drives the same scoped HTTP session without a Linux adapter.
        owner = SessionSmoke(run.smoke.url, run.psk, "gesture-restart")
        retained = "portal:g-retained"
        try:
            owner.ok("hud_publish", {"surface": retained, "content": "held", "ttl_ms": 0})
            dock = "dock:progress-bar"
            owner.ok("hud_publish", {"surface": dock, "params": {"progress": 0.5}, "ttl_ms": 120000})
            if not entry_held(owner.ok("hud_surfaces"), dock):
                raise ScenarioFailed("original HTTP session holds a dock widget", {})
            restart_owned(run)
            restored = owner.ok("hud_surfaces")
            if not entry_held(restored, dock):
                raise ScenarioFailed("original HTTP session retains its dock widget", {})
            if not any(e["s"] == retained for e in restored["surfaces"]):
                raise ScenarioFailed("original HTTP session retains its own portal", {})
            run.expect("scoped transcript survives", on(retained, lambda p: p["output"]["first_visible_line"] == "held"))
        finally:
            owner.end()
        run.expect("scoped portal released", lambda st: portal_entry(st, retained) is None)
    surfaces = run.smoke.ok("hud_surfaces")["surfaces"]
    if any(e["s"] == s and e.get("state") not in {None, "detached"} for e in surfaces):
        raise ScenarioFailed("the restarted HUD holds no portal until republished", {"surfaces": surfaces})
    run.publish(s, content="after restart")
    run.expect("republish shows only new content",
               on(s, lambda p: (p["output"]["first_visible_line"] or "").startswith("after restart")))


def scenario_resize_hotkey(run: Run) -> None:
    """16. Pointer, Ctrl+-/= and directional Ctrl+Shift+Arrow resize; republish preserves geometry and hits."""
    s = "portal:g-resize"
    open_portal(run, s, "z", count=5, expects_reply=True)
    shrunk = portal_entry(shrink(run, s, times=4), s)["rect"]
    run.key("ctrl+equal")
    grown = run.expect("Ctrl+= grows the portal", on(s, lambda p: p["rect"]["w"] > shrunk["w"] and p["rect"]["h"] > shrunk["h"]))
    rect = portal_entry(grown, s)["rect"]
    # Ctrl+Shift+Arrow selects text in a focused composer. Directional
    # resize deliberately belongs to non-composer portal focus.
    run.click(f"{s}/output")
    run.expect("OUTPUT has non-composer portal focus", on(s, lambda p: p["focus"] == "tile"))
    run.key("ctrl+shift+Left")
    narrower = run.expect("Ctrl+Shift+Left changes width only",
                          on(s, lambda p: p["rect"]["w"] < rect["w"] and p["rect"]["h"] == rect["h"]))
    rect = portal_entry(narrower, s)["rect"]
    run.key("ctrl+shift+Up")
    shorter = run.expect("Ctrl+Shift+Up changes height only",
                         on(s, lambda p: p["rect"]["w"] == rect["w"] and p["rect"]["h"] < rect["h"]))
    rect = portal_entry(shorter, s)["rect"]
    start = (int(rect["x"] + rect["w"]) - 2, int(rect["y"] + rect["h"]) - 2)
    run.drag(start, (start[0] + 60, start[1] + 40))
    run.expect("bottom-right pointer drag resizes both axes without moving the origin",
                         on(s, lambda p: p["rect"]["w"] >= rect["w"] + 40 and p["rect"]["h"] >= rect["h"] + 20
                            and p["rect"]["x"] == rect["x"] and p["rect"]["y"] == rect["y"]))
    before = portal_entry(run.settle(), s)
    run.publish(s, content="\ngeometry marker", expects_reply=True)
    run.expect("republish uses the resized OUTPUT",
                              on(s, lambda p: (p["output"]["last_visible_line"] or "").startswith("geometry marker")))
    after = portal_entry(run.settle(), s)
    if after["rect"] != before["rect"]:
        raise ScenarioFailed("republish preserves the viewer's resized frame", {"before": before, "after": after})
    # Republish resolves canonical token chrome inside the retained viewport;
    # internal reflow is allowed, but both layouts must keep paint and hits coherent.
    for layout in (before, after):
        outer, panes = layout["rect"], layout["panes"]
        header, composer, transcript = (panes[name] for name in ("header", "input", "output"))
        for name in ("header", "input", "output", "composer"):
            pane = panes[name]
            if not (outer["x"] <= pane["x"] < pane["x"] + pane["w"] <= outer["x"] + outer["w"]
                    and outer["y"] <= pane["y"] < pane["y"] + pane["h"] <= outer["y"] + outer["h"]):
                raise ScenarioFailed("resized panes and hit rect stay inside the frame", {"pane": name, "rect": pane, "frame": outer})
        if not (header["x"] == outer["x"] and header["y"] == outer["y"] and header["w"] == outer["w"]
                and transcript["y"] >= header["y"] + header["h"]
                and transcript["y"] + transcript["h"] <= composer["y"]
                and composer["y"] + composer["h"] == outer["y"] + outer["h"]
                and transcript["x"] == composer["x"] == outer["x"]
                and transcript["w"] == composer["w"] == outer["w"] and panes["composer"] == composer):
            raise ScenarioFailed("header, transcript and bottom composer hit stay aligned", {"layout": layout})
    run.click(f"{s}/output")
    run.expect("republished OUTPUT remains outside the composer hit", on(s, lambda p: p["focus"] == "tile"))
    run.click(f"{s}/composer")
    run.type("resized reply")
    run.expect("the resized composer hit takes real typing", on(s, lambda p: p["input"]["draft_chars"] == 13))
    run.key("Return")
    if [i.get("text") for i in run.take(1)] != ["resized reply"]:
        raise ScenarioFailed("the resized composer submits the exact reply", {})
    run.step("ok resized panes, republish and real pointer hit remain coherent")


def scenario_unicode_typing(run: Run) -> None:
    """Text sent as Unicode packets (on-screen keyboards, emoji panels) reaches the composer exactly."""
    s = "portal:g-unicode"
    open_portal(run, s, "n", count=5, expects_reply=True)
    run.click(f"{s}/composer")
    run.expect("composer focused", on(s, lambda p: p["focus"] == "composer"))
    text = "héllo ✓ 你好"
    run.mark()
    run.inj.type_unicode(text)
    run.step(f"type {len(text)} chars as Unicode")
    run.expect("Unicode draft", on(s, lambda p: p["input"]["draft_chars"] == len(text)))
    run.key("Return")
    items = run.take(1)
    if [i.get("text") for i in items] != [text]:
        raise ScenarioFailed("Enter submits the exact Unicode text", {"items": items})


def scenario_no_focus_steal(run: Run) -> None:
    """10. Publishing never takes the foreground from the app being typed in; its keys stay there."""
    s = "portal:g-focus"
    open_portal(run, s, "f", count=5, expects_reply=True)
    run.click(f"{s}/composer")
    run.type("abc")
    run.expect("a composer draft to protect", on(s, lambda p: p["input"]["draft_chars"] == 3))
    notepad = subprocess.Popen(["notepad.exe"])
    run.helper_pids.append(notepad.pid)
    try:
        def foreground():
            if WIN.foreground_pid() != notepad.pid:
                WIN.bring_to_front(notepad.pid)  # a window request, not injected input
            return WIN.foreground_pid() == notepad.pid, WIN.foreground_pid()
        wait_until(foreground, what="Notepad in the foreground", timeout_s=15, interval_s=0.2)
        run.step("ok Notepad foreground")
        for n in range(3):
            run.publish(s, content=f"\nbackground {n}")
        run.publish("zone:subtitle", content="background notice", ttl_ms=5000)
        run.expect("publishes shown", on(s, lambda p: (p["output"]["last_visible_line"] or "").startswith("background 2")))
        if WIN.foreground_pid() != notepad.pid:
            raise ScenarioFailed("the foreground stays with Notepad through publishes",
                                 {"foreground_pid": WIN.foreground_pid(), "hud_pid": run.pid})
        text = "typed into notepad"
        run.type(text)
        wait_until(lambda: (WIN.edit_text(notepad.pid) == text, WIN.edit_text(notepad.pid)),
                   what="Notepad receives the keys", timeout_s=SETTLE_S)
        run.expect("the HUD composer draft is untouched", on(s, lambda p: p["input"]["draft_chars"] == 3))
        if run.inputs():
            raise ScenarioFailed("no hud_input from keys typed into Notepad", {})
    finally:
        kill_pid(notepad.pid)
        notepad.wait(10)
        run.helper_pids.remove(notepad.pid)



def scenario_go_to_session(run: Run) -> None:
    """Go to switches to the exact owned window without moving it and stays absent for two matches."""
    zone, key = "zone:notification-area", "gesture-go-to-session"
    token = "tzgo-" + secrets.token_hex(4)
    notepads = []
    session = SessionSmoke(run.smoke.url, run.psk, token)

    def open_editor(name):
        # Keep the token bounded whether this Notepad includes the extension
        # in its title. The acceptance check requires distinct top-level
        # windows, each owned by the harness.
        path = run.home / (name + ".txt")
        path.write_text("Go to session gesture\n", encoding="utf-8")
        editor = subprocess.Popen(["notepad.exe", str(path)])
        notepads.append(editor)
        run.helper_pids.append(editor.pid)

        def opened():
            info = WIN.window_snapshot(editor.pid)
            return info is not None and name in info["title"], info

        info, _ = wait_until(opened, what=f"owned Notepad window for {name}",
                             timeout_s=15, interval_s=0.1)
        return info

    def question(body):
        run.mark()
        session.ok("hud_publish", {"surface": zone, "key": key, "ttl_ms": 0, "content": {
            "body": body, "actions": [{"label": "Keep", "callback_id": "kept"}]}})
        run.step(f"publish scoped Go to card {key}")

    try:
        target = open_editor(token + " target")
        other = open_editor("Unmatched gesture editor")

        def foreground_other():
            foreground = WIN.foreground_pid()
            if foreground != other["pid"]:
                WIN.bring_to_front(other["pid"])  # Window request on an owned process only.
            now = WIN.foreground_pid()
            return now == other["pid"], now

        wait_until(foreground_other, what="owned unmatched editor foreground",
                   timeout_s=SETTLE_S, interval_s=0.05)
        run.glide(1, 1)
        before = run.status()["window_activations"]
        question("Follow the session")
        run.expect("the uniquely matched Go to is drawn and ready", lambda st: bool(
            (card := notification_entry(st, key)) and card["goto"] and not card["guarded"]))
        if WIN.foreground_pid() != other["pid"] or run.status()["window_activations"] != before:
            raise ScenarioFailed("publication kept the current foreground", {"before": before,
                                 "foreground": WIN.foreground_snapshot()})
        run.expect_cursor(f"{zone}/{key}/goto", hand=True)
        run.click()
        run.expect("exact Go to window activation", lambda st: (
            st["window_activations"] == before + 1 and WIN.foreground_snapshot() == target))
        run.step(f"ok exact foreground HWND, title and unchanged rect {target['rect']}")
        run.expect("the Go to card remains live", lambda st: bool(
            (card := notification_entry(st, key)) and card["goto"] and card["chosen"] is None))
        if session.ok("hud_input", {}).get("items"):
            raise ScenarioFailed("Go to emits no scoped input", {})

        duplicate = open_editor(token + " duplicate")
        if duplicate["hwnd"] == target["hwnd"]:
            raise ScenarioFailed("two distinct eligible Notepad windows", {"target": target, "duplicate": duplicate})
        run.glide(1, 1)
        question("Two Windows titles match")
        run.settle()
        run.observe_for("two eligible windows leave the replacement without Go to", lambda st: bool(
            (card := notification_entry(st, key)) and card["goto"] is None
            and st["window_activations"] == before + 1), 0.25)
    finally:
        session.end()
        for editor in reversed(notepads):
            kill_pid(editor.pid)
            editor.wait(10)
            run.helper_pids.remove(editor.pid)

def expect_overlay_capture(run: Run, wanted: bool, what: str) -> None:
    def sample():
        state = WIN.pointer_capture_state(run.pid)
        return state["capturing"] is wanted and state["no_activate"] is True, state
    state, _ = wait_until(sample, what=what + " with WS_EX_NOACTIVATE", timeout_s=SETTLE_S)
    run.step(f"ok {what}: {state}")


def live_windows_owners(run: Run) -> list[int]:
    return sorted({pid for pid in (run.pid, *run.helper_pids) if pid and pid_alive(pid)})


def alt_tab_to_owned_editor(run: Run, editor_pids: set[int], attempt: int) -> int:
    before = WIN.foreground_identity()
    before_pid = before["pid"] if before else None
    observation = {"attempt": attempt, "before": before, "eligible_editor_pids": sorted(editor_pids),
                   "live_owned_pids_before": live_windows_owners(run)}
    last = None

    def switched_owned_editor():
        nonlocal last
        last = WIN.foreground_identity()
        # A changed PID is insufficient. Observe one of this test's two editors.
        return bool(last and last["pid"] in editor_pids and last["pid"] != before_pid), last

    try:
        run.key("alt+Tab")
        try:
            switched, _ = wait_until(switched_owned_editor, what="real Alt-Tab reaches an owned editor",
                                     timeout_s=SETTLE_S)
        except AssertionError as error:
            raise ScenarioFailed(str(error), observation) from error
        return switched["pid"]
    finally:
        observation["last"] = last
        observation["live_owned_pids_after"] = live_windows_owners(run)
        run.step("real Alt-Tab foreground")
        run.timeline[-1]["alt_tab_foreground"] = observation


def overlay_focus_etiquette(run: Run, notepad_pid: int, surface: str) -> None:
    """Real overlay focus: pane/button no-activate, registered answer chord and return.

    Reuse scenario 11's HUD, ICD and owned editor to keep combined tier-W
    occupancy bounded. Foreground requests below only prepare owned helpers;
    measured answer/exit paths never repair the foreground on the HUD's behalf.
    """
    def foreground_is(pid: int, what: str) -> None:
        wait_until(lambda: (WIN.foreground_pid() == pid, WIN.foreground_pid()),
                   what=what, timeout_s=SETTLE_S)
        run.step(f"ok {what}")

    def activate_owned(pid: int) -> None:
        def prepare():
            WIN.bring_to_front(pid)
            return WIN.foreground_pid() == pid, WIN.foreground_pid()
        wait_until(prepare, what="prepare owned app foreground", timeout_s=SETTLE_S)

    def enter(target: str) -> None:
        run.point(target)
        run.inj.move_relative(1, 0)
        expect_overlay_capture(run, True, f"native capture at {target}")

    # A real accepted pane click changes logical portal focus without stealing
    # native focus. Subsequent typing proves the OS destination as well.
    enter(f"{surface}/output")
    run.click()
    run.expect("pane click handled locally", on(surface, lambda p: p["focus"] == "tile"))
    foreground_is(notepad_pid, "pane click keeps Notepad foreground")
    run.type(" pane")
    expected = "click through pane"
    wait_until(lambda: (WIN.edit_text(notepad_pid) == expected, WIN.edit_text(notepad_pid)),
               what="Notepad receives typing after pane click", timeout_s=SETTLE_S)

    # An actual text-field click does take focus. Reply keeps it; the empty
    # outer Esc returns it, with the next physical key going to Notepad.
    run.click(f"{surface}/composer")
    foreground_is(run.pid, "composer click explicitly takes keyboard focus")
    run.type("focus reply")
    run.key("Return")
    items = run.take(1)
    if [item.get("text") for item in items] != ["focus reply"]:
        raise ScenarioFailed("focus test sends exactly one reply", items)
    foreground_is(run.pid, "reply keeps composer foreground")
    run.key("Escape")
    foreground_is(notepad_pid, "outer Esc returns to the prior app")
    run.type(" back")
    expected += " back"
    wait_until(lambda: (WIN.edit_text(notepad_pid) == expected, WIN.edit_text(notepad_pid)),
               what="next key after Esc reaches Notepad", timeout_s=SETTLE_S)

    key = "gesture-answer-chord"
    open_card(run, key)
    foreground_is(notepad_pid, "card publish does not activate the overlay")
    run.key("ctrl+shift+F9")
    run.expect("real global answer chord focuses action one", lambda status: bool(
        (card := notification_entry(status, key)) and card["focus"] == 0
        and WIN.foreground_pid() == run.pid))
    run.key("2")
    take_card_answer(run, key, f"{key}-second")
    foreground_is(notepad_pid, "digit answer restores the prior app")
    run.type(" answer")
    expected += " answer"
    wait_until(lambda: (WIN.edit_text(notepad_pid) == expected, WIN.edit_text(notepad_pid)),
               what="next physical keystroke after answer reaches Notepad", timeout_s=SETTLE_S)
    run.expect("answer keys never edit the composer", on(surface, lambda p: p["input"]["draft_chars"] == 0))
    # hud-ohgc9.5 R5.2: with no card, the chord reaches the portal whose latest
    # output still asks for a reply; its outer Esc returns to Notepad.
    run.key("ctrl+shift+F9")
    run.expect("no card: the chord focuses the waiting portal's composer",
               on(surface, lambda p: p["focus"] == "composer"))
    foreground_is(run.pid, "the chord takes keyboard focus for the composer")
    run.key("Escape")
    foreground_is(notepad_pid, "composer Esc returns to the prior app")
    run.type(" portal")
    expected += " portal"
    wait_until(lambda: (WIN.edit_text(notepad_pid) == expected, WIN.edit_text(notepad_pid)),
               what="next key after the portal visit reaches Notepad", timeout_s=SETTLE_S)
    run.publish(surface, content="\nno reply needed")
    run.expect("the portal no longer waits for a reply", on(
        surface, lambda p: (p["output"]["last_visible_line"] or "").startswith("no reply needed")))
    run.key("ctrl+shift+F9")
    run.observe_for("no card and no waiting portal means no foreground change",
                    lambda _: WIN.foreground_pid() == notepad_pid, 0.25)

    third = subprocess.Popen(["notepad.exe"])
    run.helper_pids.append(third.pid)
    try:
        activate_owned(third.pid)
        run.type("third")
        activate_owned(notepad_pid)
        key = "gesture-third-app"
        open_card(run, key)
        run.key("ctrl+shift+F9")
        run.expect("third-app test starts with a chord-focused card", lambda status: bool(
            (card := notification_entry(status, key)) and card["focus"] == 0
            and WIN.foreground_pid() == run.pid))
        # Depending on Windows' current selection, one switch reaches the
        # editor or its immediately preceding owned helper. This checks real
        # Alt-Tab focus transfer without inspecting the switcher list.
        switches = []
        for attempt in (1, 2):
            switched = alt_tab_to_owned_editor(run, {notepad_pid, third.pid}, attempt)
            switches.append(switched)
            if switched == third.pid:
                break
        final_foreground = WIN.foreground_identity()
        if final_foreground is None or final_foreground["pid"] != third.pid:
            raise ScenarioFailed("Alt-Tab reaches the third owned app",
                                 {"switches": switches, "foreground": final_foreground,
                                  "live_owned_pids": live_windows_owners(run)})
        run.step(f"ok real Alt-Tab reaches third app: {switches}")
        run.observe_for("user app switch is not undone", lambda _: WIN.foreground_pid() == third.pid, 0.25)
        enter(f"zone:notification-area/{key}/0")
        run.click()
        take_card_answer(run, key, f"{key}-first")
        foreground_is(third.pid, "later card button answer does not undo the app switch")
        run.key("Escape")
        run.type(" stays")
        wait_until(lambda: (WIN.edit_text(third.pid) == "third stays", WIN.edit_text(third.pid)),
                   what="later Esc and typing stay in the third app", timeout_s=SETTLE_S)
        run.observe_for("late card exit never restores the old app",
                        lambda _: WIN.foreground_pid() == third.pid, 0.25)

        # Closing the recorded origin while the HUD is focused must not raise
        # a different window on Esc, or dereference the retired native handle.
        key = "gesture-closed-origin"
        open_card(run, key)
        run.key("ctrl+shift+F9")
        run.expect("closed-origin test takes card focus", lambda status: bool(
            (card := notification_entry(status, key)) and card["focus"] == 0
            and WIN.foreground_pid() == run.pid))
        kill_pid(third.pid)
        third.wait(10)
        run.helper_pids.remove(third.pid)
        run.key("Escape")
        run.observe_for("closed origin leaves foreground to Windows",
                        lambda _: WIN.foreground_pid() == run.pid, 0.25)
        run.expect("closed origin does not answer the card", lambda status: bool(
            (card := notification_entry(status, key)) and card["focus"] is None and card["chosen"] is None))
    finally:
        if third.poll() is None:
            kill_pid(third.pid)
            third.wait(10)
        if third.pid in run.helper_pids:
            run.helper_pids.remove(third.pid)


def scenario_overlay_pointer(run: Run) -> None:
    """11. Relative pointer entry captures the composer; outside clicks reach owned Notepad."""
    fields = [json.loads(line).get("fields", {}) for line in run.log.read_text(errors="replace").splitlines()
              if line.startswith("{")]
    renderer = [f for f in fields if f.get("message") == "windowed: GPU adapter selected"]
    modes = [f for f in fields if str(f.get("message", "")).startswith("window mode: overlay/HUD")]
    if (len(renderer) != 1 or renderer[0].get("backend") != "Vulkan"
            or "llvmpipe" not in renderer[0].get("device_name", "").lower() or len(modes) != 1):
        raise ScenarioFailed("actual overlay uses Vulkan lavapipe", {"renderer": renderer, "modes": modes})
    run.step(f"actual overlay renderer {renderer[0]}")
    s = "portal:g-overlay"
    notepad = subprocess.Popen(["notepad.exe"])
    run.helper_pids.append(notepad.pid)
    try:
        def foreground():
            WIN.bring_to_front(notepad.pid)
            return WIN.foreground_pid() == notepad.pid, WIN.foreground_pid()
        wait_until(foreground, what="owned Notepad foreground", timeout_s=15, interval_s=0.2)
        WIN.maximize(notepad.pid)
        wait_until(lambda: (WIN.edit_rect(notepad.pid) is not None, None),
                   what="owned Notepad editor", timeout_s=SETTLE_S)
        open_portal(run, s, "overlay", count=5, expects_reply=True)
        # The production default fills small displays. Prepare outside space
        # through normal owned controls, then reset to the external app before
        # the measured entry; a full-display fixture cannot test click-through.
        run.step("prepare smaller portal before measured entry")
        run.point(f"{s}/composer")
        run.inj.move_relative(1, 0)
        run.expect("preparation reaches composer", on(s, lambda p: p["hover"] == "composer"))
        shrink(run, s)
        run.settle()
        wait_until(foreground, what="owned Notepad foreground before measured entry", timeout_s=15, interval_s=0.2)
        rect = run.portal(s)["rect"]
        # Start outside the portal. Only relative events wake raw-input entry
        # detection while the overlay is passing pointer events through.
        width, height = WIN.screen_size()
        outside = next(((x, y) for x, y in ((width - 2, height // 2), (2, height // 2),
                                           (width // 2, height - 2), (width // 2, 2))
                        if not (rect["x"] <= x <= rect["x"] + rect["w"]
                                and rect["y"] <= y <= rect["y"] + rect["h"])), None)
        if outside is None:
            raise ScenarioFailed("a point outside the portal exists", rect)
        run.inj.move_abs(*outside)
        expect_overlay_capture(run, False, "overlay passes pointer through outside portal")
        run.step("ok native overlay is click-through before relative entry")
        target = resolve_target(run.scene(), f"{s}/composer")
        deadline = time.monotonic() + SETTLE_S
        while True:
            x, y = WIN.cursor_position()
            dx, dy = target[0] - x, target[1] - y
            if abs(dx) <= 1 and abs(dy) <= 1:
                break
            if time.monotonic() >= deadline:
                raise ScenarioFailed("relative motion reaches the composer", {"cursor": [x, y], "target": target})
            run.inj.move_relative(max(-8, min(8, dx)), max(-8, min(8, dy)))
            # Observe OS cursor progress during one continuous gesture.
            time.sleep(0.005)
        run.expect("relative entry shows composer hover", on(s, lambda p: p["hover"] == "composer"))
        expect_overlay_capture(run, True, "relative entry enables native capture")
        run.step("ok relative entry enables native capture")
        run.screen_grab("overlay-pointer.entry")
        run.click()
        run.expect("entry click focuses composer", on(s, lambda p: p["focus"] == "composer"))
        run.type("overlay entry")
        run.expect("overlay receives typed text", on(s, lambda p: p["input"]["draft_chars"] == 13))
        run.key("Return")
        items = run.take(1)
        if [item.get("text") for item in items] != ["overlay entry"]:
            raise ScenarioFailed("overlay receives exactly one reply", items)
        # The prepared portal leaves owned editor space outside its bounds.
        rect = run.portal(s)["rect"]
        editor = WIN.edit_rect(notepad.pid)
        if editor is None:
            raise ScenarioFailed("owned editor remains available", {})
        left, top, right, bottom = editor
        point = (right - 20, (top + bottom) // 2)
        if not (0 <= point[0] < width and 0 <= point[1] < height) or (
                rect["x"] <= point[0] <= rect["x"] + rect["w"]
                and rect["y"] <= point[1] <= rect["y"] + rect["h"]):
            raise ScenarioFailed("click-through point is in editor outside portal", {"editor": editor, "portal": rect})
        if WIN.foreground_pid() != run.pid:
            raise ScenarioFailed("HUD is foreground before click-through", {"foreground": WIN.foreground_pid()})
        run.inj.move_abs(*point)
        expect_overlay_capture(run, False, "leaving portal restores native click-through")
        run.click()
        wait_until(lambda: (WIN.foreground_pid() == notepad.pid, WIN.foreground_pid()),
                   what="outside click foregrounds owned Notepad", timeout_s=SETTLE_S)
        run.type("click through")
        wait_until(lambda: (WIN.edit_text(notepad.pid) == "click through", WIN.edit_text(notepad.pid)),
                   what="underlying editor receives exact text", timeout_s=SETTLE_S)
        run.expect("underlying typing leaves composer empty", on(s, lambda p: p["input"]["draft_chars"] == 0))
        run.screen_grab("overlay-pointer.click-through")
        run.step("ok outside click reaches owned Notepad and typing stays there")
        overlay_focus_etiquette(run, notepad.pid, s)
    finally:
        kill_pid(notepad.pid)
        notepad.wait(10)
        run.helper_pids.remove(notepad.pid)


def release_owned_safe_mode(run: Run) -> None:
    """Undo this scenario's own pause after a failure so later scenarios do not
    inherit SAFE_MODE_ACTIVE. Best effort: the original failure is what reports."""
    try:
        if run.status().get("safe_mode") is True:
            run.key("ctrl+shift+F12")
            run.expect("a failed pause witness releases its own safe mode",
                       lambda st: st.get("safe_mode") is False)
    except Exception as error:  # noqa: BLE001 - never mask the scenario failure
        run.step(f"safe-mode release after failure did not complete: {error}")


def scenario_safe_mode(run: Run) -> None:
    """12. The real pause chord preserves an unheld portal beyond idle/reap expiry, then resumes without reap."""
    s = "portal:g-safe"
    open_portal(run, s, "m", count=5, ttl_ms=None)
    intact = on(s, lambda p: p["state"] == "Active" and tail_line("m", 4)(p))
    run.key("ctrl+shift+F12")
    # From our pause chord until its resume is observed, any failure releases
    # the pause this scenario owns so later scenarios never inherit it.
    try:
        run.expect("the pause chord sets safe mode", lambda st: st.get("safe_mode") is True)
        is_error, reply = run.smoke.call("hud_publish", {"surface": s, "content": "\nwhile paused"})
        if not is_error or reply.get("code") != "SAFE_MODE_ACTIVE":
            raise ScenarioFailed("publishing while paused returns SAFE_MODE_ACTIVE", {"reply": reply})
        run.inputs()  # exercise availability BEFORE the measured no-refresh interval
        run.snapshot("safe-mode.paused")
        paused = time.monotonic()
        # Compare absolute monotonic instants, as observe_for does: `now - paused`
        # can round below 65 at the exact instant `now >= paused + 65` holds.
        reap_deadline = paused + 65.0
        run.observe_for("safe mode preserves the unheld portal past the normal 30s+30s reap deadline",
                        lambda st: st.get("safe_mode") is True and intact(st), 65.0)
        ended = time.monotonic()
        if ended < reap_deadline:
            raise ScenarioFailed("pause observation spans the normal reap deadline",
                                 {"paused_s": ended - paused})
        paused_s = ended - paused
        run.key("ctrl+shift+F12")
        run.expect("pressed again it resumes", lambda st: st.get("safe_mode") is False)
    except BaseException:
        release_owned_safe_mode(run)
        raise
    # No publish/input/hold refresh before observing survival after the real exit.
    run.observe_for("resume does not reap the retained portal",
                    lambda st: st.get("safe_mode") is False and on(s, lambda p: p["state"] == "Active")(st), 5.0)
    # Resume invalidates measured layouts for a frame. Observe liveness above
    # throughout that transition, then require the retained text to be measured.
    run.expect("the original content is measured after resume", intact, timeout_s=1.0)
    run.snapshot("safe-mode.resumed")
    run.publish(s, content="\nafter resume")
    run.expect("publishing works again",
               on(s, lambda p: (p["output"]["last_visible_line"] or "").startswith("after resume")))
    run.step(f"ok unheld portal paused for {paused_s:.3f}s; survived 5s after resume before refresh")


def scenario_tray(run: Run) -> None:
    """Windows tray registration/tooltip, real hide chord, idle proof; real native Hide/Show when the icon is exposed."""
    status = run.expect("tray registered", lambda st: st.get("tray", {}).get("registered") is True)

    def hud_foreground():
        hud_pid = run.pid
        if not hud_pid or not pid_alive(hud_pid):
            raise Refused("no owned HUD process")
        pid = WIN.foreground_pid()
        if pid != hud_pid:
            WIN.bring_to_front(hud_pid)
            pid = WIN.foreground_pid()
        return pid == hud_pid, pid

    # Keep an owned foreground app when available. Startup and a previous
    # scenario's cleanup can leave a foreign app active.
    if (status.get("hide_hotkey") or {}).get("registered") is True:
        chord = status["hide_hotkey"]["chord"].lower()
        foreground = WIN.foreground_pid()
        if foreground not in live_windows_owners(run):
            foreground, _ = wait_until(hud_foreground, what="owned HUD foreground before hide chord",
                                       timeout_s=SETTLE_S)
        for hidden in (True, False):
            run.key(chord)
            # The pill names what is hidden while the panel is closed.
            pill = "Everything hidden" if hidden else None
            run.expect("hide chord hides everything, pill shown" if hidden
                       else "hide chord shows everything, pill gone",
                       lambda st: st["tray"].get("all_hidden") is hidden
                       and st["tray"].get("hidden_notice") == pill)
            if WIN.foreground_pid() != foreground:
                raise ScenarioFailed("the hide chord leaves the foreground app as it was",
                                     {"before": foreground, "after": WIN.foreground_pid()})
        run.step(f"ok real hide chord {chord}: Hide all and back, pill shown, foreground kept")
    else:
        run.step(f"hide chord not registered: {json.dumps(status.get('hide_hotkey'))}")
    tray = status["tray"]
    tooltip = tray.get("tooltip", "")
    if len(tooltip.splitlines()) != 2 or len(tooltip.encode("utf-16-le")) > 254:
        raise ScenarioFailed("two-line bounded tray tooltip", tray)
    idle = run.settle()
    frames, since = idle["frames_presented"], idle["idle_since_ms"]
    run.observe_for("tray schedules no idle frames", lambda st:
                    st["frames_presented"] == frames and st["idle_since_ms"] >= since, 0.5)
    wait_until(hud_foreground, what="owned HUD foreground before tray input", timeout_s=SETTLE_S)
    probe = {}
    try:
        rect = WIN.tray_rect(tray["hwnd"], tray["icon_id"], run.pid,
                             expected_tooltip=tooltip, diagnostics=probe)
    finally:
        run.step(f"owned tray visibility probe {json.dumps(probe)}")
    if rect is None:
        run.step("limited tray proof: registration/tooltip/idle passed; icon in overflow or not exposed, no menu input injected")
        return
    x, y = (rect[0] + rect[2]) // 2, (rect[1] + rect[3]) // 2
    for hidden in (True, False):
        run.inj.move_abs(x, y)
        run.inj.click(3)
        run.expect("native tray menu active", lambda st: st["tray"]["menu_open"] is True)
        # Default Open panel is first, Pause/Resume second, Hide/Show third.
        for key in ("Home", "Down", "Down", "Return"):
            run.inj.key(key)
        run.expect("native Hide all" if hidden else "native Show all",
                   lambda st: st["tray"]["all_hidden"] is hidden and st["tray"]["menu_open"] is False)
    run.step("ok exposed tray: real right-click and keyboard Hide all / Show all")


def scenario_tray_answer(run: Run) -> None:
    """Tray left click with a question waiting focuses it; Esc returns keys to Notepad (informational)."""
    run.expect("tray registered", lambda st: st.get("tray", {}).get("registered") is True)
    notepad = subprocess.Popen(["notepad.exe"])
    run.helper_pids.append(notepad.pid)
    try:
        def foreground():
            if WIN.foreground_pid() != notepad.pid:
                WIN.bring_to_front(notepad.pid)  # a window request, not injected input
            return WIN.foreground_pid() == notepad.pid, WIN.foreground_pid()
        wait_until(foreground, what="owned Notepad foreground", timeout_s=15, interval_s=0.2)
        key = "gesture-tray-answer"
        open_card(run, key)
        status = run.expect("a left click would answer", lambda st: st["tray"].get("click") == "answer")
        tray = status["tray"]
        if not tray["tooltip"].splitlines()[0].endswith(" · click to answer"):
            raise ScenarioFailed("the tooltip announces what a click does", tray)
        probe = {}
        try:
            rect = WIN.tray_rect(tray["hwnd"], tray["icon_id"], run.pid,
                                 expected_tooltip=tray["tooltip"], diagnostics=probe)
        finally:
            run.step(f"owned tray visibility probe {json.dumps(probe)}")
        if rect is None:
            run.step("limited tray-answer proof: click rule and tooltip passed; icon in overflow, no click injected")
            return
        wait_until(foreground, what="owned Notepad foreground before the tray click", timeout_s=15, interval_s=0.2)
        run.inj.move_abs((rect[0] + rect[2]) // 2, (rect[1] + rect[3]) // 2)
        run.inj.click()
        run.expect("tray click focuses the question's first action", lambda st: bool(
            (card := notification_entry(st, key)) and card["focus"] == 0
            and WIN.foreground_pid() == run.pid))
        run.key("Escape")
        wait_until(lambda: (WIN.foreground_pid() == notepad.pid, WIN.foreground_pid()),
                   what="Esc returns to the app that was in front", timeout_s=SETTLE_S)
        run.expect("Esc leaves the card unanswered", lambda st: bool(
            (card := notification_entry(st, key)) and card["focus"] is None and card["chosen"] is None))
        run.type("after tray")
        wait_until(lambda: (WIN.edit_text(notepad.pid) == "after tray", WIN.edit_text(notepad.pid)),
                   what="the next keystroke reaches Notepad", timeout_s=SETTLE_S)
        run.step("ok real tray click answers; Esc returns keys to Notepad")
    finally:
        kill_pid(notepad.pid)
        notepad.wait(10)
        run.helper_pids.remove(notepad.pid)


CAPTURE_RGB = (255, 0, 255)  # magenta: nothing else on a CI desktop is this colour


def colour_pixels(frame: tuple[int, int, bytes], rgb: tuple[int, int, int], tolerance: int = 12,
                  step: int = 3) -> int:
    """Sampled pixels within `tolerance` of `rgb` (every `step`th pixel each way)."""
    width, height, rgba = frame
    count = 0
    for y in range(0, height, step):
        row = y * width * 4
        for x in range(0, width, step):
            i = row + x * 4
            if all(abs(rgba[i + c] - rgb[c]) <= tolerance for c in range(3)):
                count += 1
    return count


def set_exclude_from_capture(run: Run, original: str, on: bool) -> None:
    """Rewrite the owned config with `[runtime] exclude_from_capture`, or restore it."""
    text = original
    if on:
        text = original.replace("[runtime]\n", "[runtime]\nexclude_from_capture = true\n", 1)
        if text == original:
            text = original + "\n[runtime]\nexclude_from_capture = true\n"
    run.config.write_text(text, encoding="utf-8")
    run.step(f"config exclude_from_capture = {str(on).lower()}")


def prove_excluded(run: Run, show_colour: Callable[[], None]) -> None:
    """With exclusion applied the desktop capture lacks the colour; /admin/screenshot keeps it."""
    run.expect("capture exclusion applied",
               lambda st: (st.get("capture_exclusion") or {}).get("applied") is True)
    show_colour()
    on_desktop = colour_pixels(WIN.desktop_rgba(), CAPTURE_RGB)
    in_screenshot = colour_pixels(run.frame(), CAPTURE_RGB)
    run.screen_grab("capture-exclusion.on")
    if on_desktop:
        raise ScenarioFailed("an excluded HUD is absent from the desktop capture",
                             {"desktop_pixels": on_desktop})
    if not in_screenshot:
        raise ScenarioFailed("/admin/screenshot still shows the excluded HUD", {"frame_pixels": 0})
    run.step(f"ok excluded: desktop 0 pixels, /admin/screenshot {in_screenshot}")


def restore_capture_setting(run: Run, original: str) -> str | None:
    """Restore the config and restart; the error text, logged, when that fails."""
    try:
        set_exclude_from_capture(run, original, False)
        restart_owned(run)
    except Exception as err:  # noqa: BLE001 - reported by the caller, never masks a failure
        error = f"{type(err).__name__}: {err}"
        run.step(f"restore restart failed: {error}")
        return error
    return None


def scenario_capture_exclusion(run: Run) -> None:
    """R5.2 S1: Hide from screen capture removes the HUD from desktop captures, not /admin/screenshot."""
    pip = "zone:pip"
    if not any(e["s"] == pip for e in run.smoke.ok("hud_surfaces")["surfaces"]):
        run.step(f"skipped: no {pip} to publish a solid colour into")
        return
    r, g, b = (c / 255 for c in CAPTURE_RGB)

    def show_colour() -> None:
        run.publish(pip, content={"type": "solid_color", "r": r, "g": g, "b": b})
        run.settle()

    show_colour()
    shown = colour_pixels(WIN.desktop_rgba(), CAPTURE_RGB)
    if shown == 0:
        raise ScenarioFailed("the published colour is on the desktop before exclusion", {"pixels": 0})
    run.step(f"ok desktop shows the colour ({shown} sampled pixels)")

    original = run.config.read_text(encoding="utf-8")
    try:
        set_exclude_from_capture(run, original, True)
        status = restart_owned(run)
        exclusion = status.get("capture_exclusion") or {}
        if exclusion.get("supported") is False or exclusion.get("reason") == "remote":
            run.step(f"limited proof: exclusion not in force here: {json.dumps(exclusion)}")
        else:
            prove_excluded(run, show_colour)
    finally:
        # A failed restore restart is logged, never raised here: it must not
        # mask the ScenarioFailed that may already be propagating.
        restore_error = restore_capture_setting(run, original)
    if restore_error:
        raise ScenarioFailed("the HUD restarts with the setting restored", {"error": restore_error})
    show_colour()
    if not colour_pixels(WIN.desktop_rgba(), CAPTURE_RGB):
        raise ScenarioFailed("the colour is back on the desktop once the setting is restored", {})
    run.step("ok restored: the desktop shows the HUD again")


def scenario_overlay_shell(run: Run) -> None:
    """Native overlay styles, focused Alt+F4 survival, capture affinity and desktop switching when available."""
    editors = []
    key = "gesture-overlay-shell"

    def open_editor():
        editor = subprocess.Popen(["notepad.exe"])
        editors.append(editor)
        run.helper_pids.append(editor.pid)

        def foreground():
            if WIN.foreground_pid() != editor.pid:
                WIN.bring_to_front(editor.pid)
            return WIN.foreground_pid() == editor.pid, WIN.foreground_pid()

        wait_until(foreground, what="owned desktop test editor foreground", timeout_s=SETTLE_S)
        return editor.pid

    def style(capturing):
        def observed():
            state = WIN.pointer_capture_state(run.pid)
            return (state["capturing"] is capturing and state["no_activate"] is True
                    and state["tool_window"] is True and state["app_window"] is False), state

        state, _ = wait_until(observed, what="native topmost tool-window policy",
                              timeout_s=SETTLE_S)
        run.step(f"ok topmost overlay styles, capturing={capturing}: {state}")

    try:
        original_desktop_editor = open_editor()
        open_card(run, key)
        style(False)
        run.point(f"zone:notification-area/{key}/0")
        run.inj.move_relative(1, 0)
        style(True)
        run.glide(1, 1)
        style(False)
        run.expect("admin status sees a visible topmost overlay", lambda st: bool(
            (native := (st["displays"][0].get("window_state") or {}))
            and native.get("topmost") is True and native.get("visible") is True))

        run.key("ctrl+shift+F9")
        run.expect("answer chord focuses the owned HUD card", lambda st: bool(
            (card := notification_entry(st, key)) and card["focus"] == 0
            and WIN.foreground_pid() == run.pid))
        pid = run.pid
        message = "close request ignored on an overlay; quit from the tray"
        before = run.log.read_text(encoding="utf-8", errors="replace").count(message)
        run.key("alt+F4")
        run.expect("one overlay close ignored and the focused card stays", lambda st: bool(
            st["pid"] == pid and (card := notification_entry(st, key))
            and card["focus"] == 0 and WIN.foreground_pid() == pid
            and run.log.read_text(encoding="utf-8", errors="replace").count(message) == before + 1))
        run.key("Escape")
        wait_until(lambda: (WIN.foreground_pid() == original_desktop_editor, WIN.foreground_pid()),
                   what="outer Esc restores the owned editor", timeout_s=SETTLE_S)

        # Capture affinity runs before the desktop probe, whose physical
        # capture is the least certain leg on a hosted VM.
        original_config = run.config.read_text(encoding="utf-8")
        restore_error = None
        try:
            set_exclude_from_capture(run, original_config, True)
            status = restart_owned(run)
            report = status.get("capture_exclusion") or {}
            if report.get("supported") is False or report.get("reason") == "remote":
                run.step(f"limited capture-affinity proof on this session: {report}")
            else:
                run.expect("exclusion still applied after installing the tool-window policy", lambda st:
                           (st.get("capture_exclusion") or {}).get("applied") is True)
            style(False)
        finally:
            restore_error = restore_capture_setting(run, original_config)
        if restore_error:
            raise ScenarioFailed("overlay restarted with capture setting restored", {"error": restore_error})
        open_card(run, key)
        overlay_shell_desktop_probe(run, key, original_desktop_editor, open_editor)
    finally:
        for editor in reversed(editors):
            kill_pid(editor.pid)
            editor.wait(10)
            run.helper_pids.remove(editor.pid)


def prove_overlay_shell_desktop_baseline(run: Run, editor_pid: int,
                                        editor_is_current: Callable[[], bool | None]) -> bool:
    """True once the physical desktop shows the swatch; False records a capture limit."""
    observation = {"editor_pid": editor_pid, "compositor_pixels": colour_pixels(run.frame(), CAPTURE_RGB)}
    if not observation["compositor_pixels"]:
        raise ScenarioFailed("the HUD renders the test swatch before the desktop switch", observation)

    if WIN.foreground_pid() != editor_pid and editor_is_current() is True:
        WIN.bring_to_front(editor_pid)
    capture = None

    def observe():
        nonlocal capture
        foreground_before = WIN.foreground_pid()
        capture = WIN.desktop_rgba()
        foreground_after = WIN.foreground_pid()
        desktop_pixels = colour_pixels(capture, CAPTURE_RGB)
        observation.update(foreground_before=foreground_before, foreground_after=foreground_after,
                           desktop_pixels=desktop_pixels)
        return foreground_before == foreground_after == editor_pid and desktop_pixels > 0, observation

    what = "the HUD test swatch is visible before the desktop switch"
    try:
        wait_until(observe, what=what, timeout_s=SETTLE_S, interval_s=0.1)
    except AssertionError:
        stable = observation.get("foreground_before") == observation.get("foreground_after") == editor_pid
        if not (stable and observation.get("desktop_pixels") == 0):
            raise ScenarioFailed(what, observation) from None
        # Hosted runs drew the swatch in the compositor while the desktop
        # capture had none under an unchanged owned foreground; fullscreen sees
        # it with the same helper. Without a desktop baseline no switch is
        # proved; the owner's physical check covers virtual desktops.
        run.step(f"limited desktop proof: the desktop capture lacks the compositor swatch: {observation}")
        return False
    finally:
        if capture is not None:
            run.screen_grab("overlay-shell.before-switch", frame=capture)
    run.step(f"ok {what}: {observation}")
    return True


def overlay_shell_desktop_probe(run: Run, card_key: str, original_editor: int, open_editor: Callable[[], int]) -> None:
    """Prove a desktop switch on an ordinary owned HWND and HUD pixels on the physical display."""
    original_window = WIN.owned_window_handle(original_editor)

    def original_is_current() -> bool | None:
        if original_window is None:
            return None
        return WIN.owned_window_on_current_desktop(original_editor, original_window)

    def observe_original(wanted: bool) -> tuple[bool, bool | None]:
        current = original_is_current()
        return current is wanted, current

    def observe_restored():
        current, foreground = original_is_current(), WIN.foreground_pid()
        return current is True and foreground == original_editor, (current, foreground)

    if original_is_current() is not True:
        run.step("limited desktop proof: the runner cannot identify the owned editor's active virtual desktop")
        return
    pip = "zone:pip"
    r, g, b = (c / 255 for c in CAPTURE_RGB)
    run.publish(pip, content={"type": "solid_color", "r": r, "g": g, "b": b})
    run.settle()
    if not prove_overlay_shell_desktop_baseline(run, original_editor, original_is_current):
        return
    if original_is_current() is not True:
        run.step("limited desktop proof: the original virtual desktop could not be confirmed before switching")
        return

    switch_confirmed = False
    try:
        run.key("win+ctrl+d")
        try:
            wait_until(lambda: observe_original(False), what="owned editor is off the current desktop",
                       timeout_s=3, interval_s=0.1)
        except AssertionError:
            pass
        else:
            switch_confirmed = True
            wait_until(lambda: (colour_pixels(WIN.desktop_rgba(), CAPTURE_RGB) > 0, None),
                       what="the HUD swatch is visible on the second desktop", timeout_s=SETTLE_S)
            status = run.expect("the question remains live on the second desktop", lambda st: bool(
                notification_entry(st, card_key)))
            run.screen_grab("overlay-shell.second-desktop")
            run.step(f"ok switched desktops and observed HUD pixels; window_state="
                     f"{[d.get('window_state') for d in status['displays']]}")
    finally:
        current = original_is_current()
        if current is None or (current is True and not switch_confirmed):
            # The shell may process the new-desktop chord after the proof deadline.
            try:
                current, _ = wait_until(lambda: observe_original(False), what="late virtual desktop switch",
                                        timeout_s=SETTLE_S, interval_s=0.1)
            except AssertionError:
                current = original_is_current()
        try:
            if current is None:
                raise AssertionError("the original editor's desktop membership is unknown")
            if current is False:
                # Guard the cleanup chord with a new owned foreground on the switched desktop.
                cleanup_editor = open_editor()
                cleanup_window = WIN.owned_window_handle(cleanup_editor)
                current = original_is_current()
                if current is not True:
                    if (current is not False or cleanup_window is None
                            or WIN.owned_window_on_current_desktop(cleanup_editor, cleanup_window) is not True):
                        raise AssertionError("could not identify an owned window on the switched desktop")
                    run.key("win+ctrl+F4")
                wait_until(lambda: observe_original(True), what="the original virtual desktop is active again",
                           timeout_s=SETTLE_S)
            WIN.bring_to_front(original_editor)
            wait_until(observe_restored, what="original editor foreground restored", timeout_s=SETTLE_S)
        except (AssertionError, Refused) as error:
            raise ScenarioFailed("verify restoration of the original virtual desktop", str(error)) from error
    if not switch_confirmed:
        run.step("limited desktop proof: the runner did not establish a switch within the proof deadline")


def percentile_ms(samples: list[float], p: float) -> float:
    """Nearest-rank percentile in milliseconds (matching repo p95 convention)."""
    if not samples or not (0.0 < p <= 100.0):
        raise ValueError(f"invalid percentile inputs: n={len(samples)}, p={p}")
    ordered = sorted(samples)
    return ordered[max(0, math.ceil((p / 100.0) * len(ordered)) - 1)]


def reply_latency_payload(
    injector: str,
    portal_poll_ms: list[float],
    card_publish_poll_ms: list[float],
) -> tuple[dict, str]:
    """Summarize reply-latency-poll samples into artifact payload + stdout line."""
    combined_ms = portal_poll_ms + card_publish_poll_ms
    groups = (
        ("portal_poll", portal_poll_ms),
        ("card_publish_poll", card_publish_poll_ms),
        ("combined", combined_ms),
    )
    payload: dict = {"injector": injector}
    parts: list[str] = []
    for name, samples in groups:
        p50 = round(percentile_ms(samples, 50), 2)
        p95 = round(percentile_ms(samples, 95), 2)
        peak = round(max(samples), 2)
        payload[name] = {
            "n": len(samples),
            "samples_ms": [round(ms, 2) for ms in samples],
            "p50_ms": p50,
            "p95_ms": p95,
            "max_ms": peak,
        }
        parts.append(f"{name} n={len(samples)} p50={p50:.1f}ms p95={p95:.1f}ms max={peak:.1f}ms")
    return payload, "reply-latency-poll: " + " | ".join(parts)


def scenario_overlay_topmost_drift(run: Run) -> None:
    """hud-jm8nq.28: an overlay pushed under Notepad while still styled topmost is reasserted on the next status probe."""
    notepad = subprocess.Popen(["notepad.exe"])
    run.helper_pids.append(notepad.pid)
    hud = None
    try:
        editor, _ = wait_until(lambda: ((h := WIN.owned_window_handle(notepad.pid)) is not None, h),
                               what="owned Notepad window", timeout_s=SETTLE_S)
        width, height = WIN.screen_size()
        overlays = [w["hwnd"] for w in WIN.pointer_capture_state(run.pid)["windows"]
                    if w["rect"] == [0, 0, width, height] and w["style_ex"] & WIN.WS_EX_TOPMOST]
        if len(overlays) != 1:
            raise ScenarioFailed("one primary overlay window", {"overlays": overlays})
        hud = overlays[0]
        if not WIN.precedes(hud, editor):
            raise ScenarioFailed("the overlay starts above Notepad", run.status())
        dropped = WIN.drop_out_of_topmost_band(hud, editor)
        run.step(f"dropped overlay under Notepad: {dropped}")
        if not dropped["below"]:
            raise ScenarioFailed("Notepad is above the overlay after the drop", dropped)
        # The first probe reports the drift and queues the no-activate reassertion.
        native = run.status()["displays"][0].get("window_state") or {}
        run.step(f"first probe after the drop: {native}")
        drift = "below_normal" if native.get("below_normal") else "style" if not native.get("topmost") else None
        if drift is None:
            raise ScenarioFailed("the probe reports the drift", {"window_state": native, "dropped": dropped})
        run.expect("the overlay is reasserted above Notepad", lambda st: bool(
            (state := st["displays"][0].get("window_state") or {})
            and state.get("topmost") is True and state.get("below_normal") is False
            and WIN.precedes(hud, editor)))
        run.snapshot("overlay-topmost-drift.reasserted")
        run.step(f"ok reasserted after {drift} drift; style write kept={dropped['style_topmost']}")
    finally:
        if hud is not None:
            WIN.restore_topmost(hud)
        kill_pid(notepad.pid)
        notepad.wait(10)
        run.helper_pids.remove(notepad.pid)


def scenario_reply_latency_poll(run: Run) -> None:
    """REQ-pending-input-011: measure OS-input-to-hud_input poll latency (portal + card publish)."""
    portal, zone = "portal:g-latency", "zone:notification-area"
    session = SessionSmoke(run.smoke.url, run.psk, "latency-poll")
    portal_poll_ms: list[float] = []
    card_publish_poll_ms: list[float] = []
    try:
        session.ok("hud_publish", {"surface": portal, "content": "ready", "expects_reply": True, "ttl_ms": 0})
        run.expect(f"{portal} drawn", on(portal, lambda p: p["output"]["at_tail"]))
        run.settle()

        # Path A: portal_poll (N = 10)
        run.click(f"{portal}/composer")
        run.expect("latency composer focused", on(portal, lambda p: p["focus"] == "composer"))
        for i in range(10):
            text = f"poll-reply-{i:02d}"
            run.type(text)
            run.expect(f"local echo {i}", on(portal, lambda p, n=len(text): p["input"]["draft_chars"] == n))
            t0 = time.perf_counter()
            run.inj.key("Return")
            got = session.ok(
                "hud_input",
                {"wait_ms": int(SETTLE_S * 1000), "max_items": 20},
                timeout_s=10 + SETTLE_S,
            )
            t1 = time.perf_counter()
            items = got.get("items") or []
            if len(items) != 1 or items[0].get("text") != text:
                raise ScenarioFailed(f"portal_poll sample {i} exact reply", {"expected": text, "items": items})
            session.ok("hud_input", {"ack": [items[0]["id"]]})
            ms = (t1 - t0) * 1000.0
            if not (0.0 < ms < SETTLE_S * 1000.0):
                raise ScenarioFailed(f"portal_poll sample {i} latency bounds", {"ms": ms})
            portal_poll_ms.append(ms)

        # Path B: card_publish_poll (N = 5) — live proof of scope-wide pending_input
        for i in range(5):
            run.glide(1, 1)
            key, cb = f"latency-card-{i:02d}", f"latency-pick-{i:02d}"
            session.ok("hud_publish", {
                "surface": zone, "key": key, "ttl_ms": 0,
                "content": {"body": f"Latency card {i}", "actions": [{"label": "Pick", "callback_id": cb}]},
            })
            run.expect(
                f"card {key} drawn and unguarded",
                lambda st, k=key: bool(
                    (card := notification_entry(st, k))
                    and card.get("state") != "exiting"
                    and not card.get("guarded")
                ),
            )
            run.settle()
            run.point(f"{zone}/{key}/0")
            run.expect(f"hand over {key}/0", lambda st: st.get("cursor") == "hand")
            t0 = time.perf_counter()
            run.inj.click()
            deadline = t0 + SETTLE_S
            while True:
                pub = session.ok("hud_publish", {"surface": portal, "key": "step", "content": f"step {i}"})
                if pub.get("pending_input", 0) >= 1:
                    break
                if time.perf_counter() >= deadline:
                    raise ScenarioFailed(f"card_publish_poll sample {i} pending_input >= 1", {"publish": pub})
                time.sleep(0.01)
            got = session.ok("hud_input", {"max_items": 20})
            t1 = time.perf_counter()
            items = got.get("items") or []
            if len(items) != 1 or items[0].get("action") != cb or items[0].get("key") != key:
                raise ScenarioFailed(f"card_publish_poll sample {i} callback item", {"expected": cb, "items": items})
            session.ok("hud_input", {"ack": [items[0]["id"]]})
            after = session.ok("hud_publish", {"surface": portal, "key": "step", "content": f"acked {i}"})
            if after.get("pending_input") != 0:
                raise ScenarioFailed(f"card_publish_poll sample {i} cleared to 0", {"after": after})
            run.expect(f"card {key} exited", lambda st, k=key: notification_entry(st, k) is None)
            ms = (t1 - t0) * 1000.0
            if not (0.0 < ms < SETTLE_S * 1000.0):
                raise ScenarioFailed(f"card_publish_poll sample {i} latency bounds", {"ms": ms})
            card_publish_poll_ms.append(ms)

        payload, summary = reply_latency_payload(run.injector, portal_poll_ms, card_publish_poll_ms)
        print(summary, flush=True)
        run.timeline.append({"t": round(time.monotonic(), 3), "step": "reply-latency-poll", "reply_latency_poll": payload})
        (run.out / "reply-latency-poll.json").write_text(json.dumps(payload, indent=1), encoding="utf-8")
    finally:
        session.end()


def reply_push_latency_payload(
    injector: str,
    portal_push_ms: list[float],
    card_push_ms: list[float],
    hook_empty_ms: list[float],
    hook_pending_ms: list[float],
) -> tuple[dict, str]:
    """Summarize reply-latency-push samples into artifact payload + stdout line."""
    combined_ms = portal_push_ms + card_push_ms
    groups = (
        ("portal_push", portal_push_ms),
        ("card_push", card_push_ms),
        ("combined", combined_ms),
        ("hook_empty", hook_empty_ms),
        ("hook_pending", hook_pending_ms),
    )
    payload: dict = {"injector": injector}
    parts: list[str] = []
    for name, samples in groups:
        p50 = round(percentile_ms(samples, 50), 2)
        p95 = round(percentile_ms(samples, 95), 2)
        peak = round(max(samples), 2)
        payload[name] = {
            "n": len(samples),
            "samples_ms": [round(ms, 2) for ms in samples],
            "p50_ms": p50,
            "p95_ms": p95,
            "max_ms": peak,
        }
        parts.append(f"{name} n={len(samples)} p50={p50:.1f}ms p95={p95:.1f}ms max={peak:.1f}ms")
    return payload, "reply-latency-push: " + " | ".join(parts)


@contextmanager
def stdio_environment(run: Run, label: str):
    """Keep a private pairing, hook socket directory and session record across launches."""
    # Keep AF_UNIX hook paths short even with a long inherited TMPDIR.
    with tempfile.TemporaryDirectory(prefix="hud-stdio-", dir="/tmp") as tmp:
        root = Path(tmp)
        home = root / "h"
        xdg = root / "r"
        cfg = home / ".config/tze-hud"
        cfg.mkdir(mode=0o700, parents=True)
        xdg.mkdir(mode=0o700, parents=True)
        psk_path = cfg / "127.0.0.1.psk"
        with os.fdopen(os.open(psk_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as stream:
            stream.write(run.psk)
        ep_path = cfg / "127.0.0.1.endpoint.json"
        ep_path.write_text(json.dumps({
            "schema": 2,
            "mcp_url": f"http://127.0.0.1:{run.port}/mcp",
            "psk_sha256": hashlib.sha256(run.psk.encode()).hexdigest(),
            "grpc_target": None,
        }), encoding="utf-8")
        ep_path.chmod(0o600)
        yield {
            "PATH": os.environ["PATH"], "CLAUDE_PROJECT_DIR": label,
            "HOME": str(home),
            "XDG_RUNTIME_DIR": str(xdg),
            "HUD_HOST": f"127.0.0.1:{run.port}",
        }


@contextmanager
def stdio_adapter(env: dict):
    """Launch one real Linux adapter as a direct child of the gesture runner."""
    adapter_script = REPO / ".claude/skills/user-test/scripts/hud_mcp_stdio.py"
    with subprocess.Popen(
        [sys.executable, "-u", str(adapter_script)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        env=env, bufsize=0,
    ) as proc:
        req_seq = 0

        def send_rpc(method: str, params: dict | None = None, *, notify: bool = False) -> dict | None:
            nonlocal req_seq
            msg: dict = {"jsonrpc": "2.0", "method": method}
            if params is not None:
                msg["params"] = params
            if not notify:
                req_seq += 1
                msg["id"] = req_seq
            assert proc.stdin is not None and proc.stdout is not None
            proc.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
            proc.stdin.flush()
            if notify:
                return None
            if not select.select([proc.stdout], [], [], 15)[0]:
                raise ScenarioFailed(f"adapter timeout during {method}", {})
            line = proc.stdout.readline()
            if not line:
                raise ScenarioFailed(f"adapter EOF during {method}", {})
            reply = json.loads(line)
            if reply.get("id") != req_seq or "error" in reply:
                raise ScenarioFailed(f"adapter RPC error on {method}", reply)
            return reply

        def tool_ok(name: str, arguments: dict) -> dict:
            reply = send_rpc("tools/call", {"name": name, "arguments": arguments})
            assert reply is not None
            res = reply["result"]
            if res.get("isError"):
                raise ScenarioFailed(f"tool {name} returned isError", res)
            return json.loads(res["content"][0]["text"])

        try:
            send_rpc("initialize", {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": env["CLAUDE_PROJECT_DIR"], "version": "1"},
            })
            send_rpc("notifications/initialized", notify=True)
            yield proc, tool_ok
        finally:
            if proc.stdin and not proc.stdin.closed:
                proc.stdin.close()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def scenario_reply_latency_push(run: Run) -> None:
    """hud-ywji8.8 Tier L: real stdio adapter + reply_hook.py latency vs OS input."""
    portal, zone = "portal:g-push", "zone:notification-area"
    portal_hook = REPO / ".claude/skills/hud-projection/scripts/portal_hook.py"
    reply_hook = REPO / ".claude/skills/hud-projection/scripts/reply_hook.py"
    prompt_id = "e53cb2ed-891a-4c88-9a7b-c64a41f06cf2"
    portal_push_ms: list[float] = []
    card_push_ms: list[float] = []
    hook_empty_ms: list[float] = []
    hook_pending_ms: list[float] = []

    with stdio_environment(run, "gesture-push") as env, stdio_adapter(env) as (_, tool_ok):
        def send_hook(event_name: str, **extra: object) -> None:
            payload = {"hook_event_name": event_name, "session_id": "g-push", "prompt_id": prompt_id, **extra}
            res = subprocess.run(
                [sys.executable, str(portal_hook)],
                input=json.dumps(payload).encode("utf-8"),
                capture_output=True, timeout=2, env=env,
            )
            if (res.returncode, res.stdout, res.stderr) != (0, b"", b""):
                raise ScenarioFailed(f"portal_hook {event_name} failed", {"rc": res.returncode})

        def call_reply_hook(payload: bytes = b'{"tool_calls":[]}') -> tuple[dict | None, float]:
            s0 = time.perf_counter()
            res = subprocess.run(
                [sys.executable, "-I", "-S", str(reply_hook)],
                input=payload, capture_output=True, timeout=2, env=env,
            )
            ms = (time.perf_counter() - s0) * 1000.0
            if res.returncode != 0 or res.stderr:
                raise ScenarioFailed("reply_hook failed", {"rc": res.returncode, "err": res.stderr.decode("utf-8", "replace")})
            return (json.loads(res.stdout) if res.stdout else None), ms

        def wait_push(deadline: float, label: str) -> tuple[dict, float, float]:
            while time.perf_counter() < deadline:
                got, hook_ms = call_reply_hook()
                if got is not None:
                    return got, time.perf_counter(), hook_ms
                time.sleep(0.01)
            raise ScenarioFailed(f"{label} reply_hook timed out", {})

        tool_ok("hud_publish", {"surface": portal, "content": "ready", "expects_reply": True, "ttl_ms": 0})
        run.expect(f"{portal} drawn", on(portal, lambda p: p["output"]["at_tail"]))
        run.settle()
        send_hook("UserPromptSubmit")
        time.sleep(0.05)

        empty, ems = call_reply_hook()
        if empty is not None:
            raise ScenarioFailed("empty batch returned unexpected context", empty)
        hook_empty_ms.append(ems)

        # Path A: portal typed replies (N = 10)
        run.click(f"{portal}/composer")
        run.expect("push composer focused", on(portal, lambda p: p["focus"] == "composer"))
        for i in range(10):
            text = f"push-reply-{i:02d}"
            run.type(text)
            run.expect(f"push echo {i}", on(portal, lambda p, n=len(text): p["input"]["draft_chars"] == n))
            t0 = time.perf_counter()
            run.inj.key("Return")
            got, t1, hms = wait_push(t0 + SETTLE_S, f"portal_push {i}")
            expected = f"Owner replied on the HUD (no ACK needed):\n{portal}: {text}"
            if got != {"hookSpecificOutput": {"hookEventName": "PostToolBatch", "additionalContext": expected}}:
                raise ScenarioFailed(f"portal_push {i} payload mismatch", {"expected": expected, "got": got})
            hook_pending_ms.append(hms)
            dup, ems = call_reply_hook()
            if dup is not None:
                raise ScenarioFailed(f"portal_push {i} delivered twice", dup)
            hook_empty_ms.append(ems)
            ms = (t1 - t0) * 1000.0
            if not (0.0 < ms < SETTLE_S * 1000.0):
                raise ScenarioFailed(f"portal_push {i} latency bounds", {"ms": ms})
            portal_push_ms.append(ms)

        # Path B: card presses (N = 5)
        for i in range(5):
            run.glide(1, 1)
            key, cb = f"push-card-{i:02d}", f"push-pick-{i:02d}"
            tool_ok("hud_publish", {
                "surface": zone, "key": key, "ttl_ms": 0,
                "content": {"body": f"Push card {i}", "actions": [{"label": "Pick", "callback_id": cb}]},
            })
            run.expect(
                f"push card {key} drawn and unguarded",
                lambda st, k=key: bool(
                    (card := notification_entry(st, k))
                    and card.get("state") != "exiting"
                    and not card.get("guarded")
                ),
            )
            run.settle()
            run.point(f"{zone}/{key}/0")
            run.expect(f"hand over {key}/0", lambda st: st.get("cursor") == "hand")
            t0 = time.perf_counter()
            run.inj.click()
            got, t1, hms = wait_push(t0 + SETTLE_S, f"card_push {i}")
            expected = f"Owner replied on the HUD (no ACK needed):\n{zone} key={key} action={cb}: (pressed)"
            if got != {"hookSpecificOutput": {"hookEventName": "PostToolBatch", "additionalContext": expected}}:
                raise ScenarioFailed(f"card_push {i} payload mismatch", {"expected": expected, "got": got})
            hook_pending_ms.append(hms)
            dup, ems = call_reply_hook()
            if dup is not None:
                raise ScenarioFailed(f"card_push {i} delivered twice", dup)
            hook_empty_ms.append(ems)
            run.expect(f"push card {key} exited", lambda st, k=key: notification_entry(st, k) is None)
            ms = (t1 - t0) * 1000.0
            if not (0.0 < ms < SETTLE_S * 1000.0):
                raise ScenarioFailed(f"card_push {i} latency bounds", {"ms": ms})
            card_push_ms.append(ms)

        # Option B human X dismiss check
        run.glide(1, 1)
        dkey = "push-dismiss"
        tool_ok("hud_publish", {
            "surface": zone, "key": dkey, "ttl_ms": 0,
            "content": {"body": "Dismiss check", "actions": [{"label": "Ok", "callback_id": "ok"}]},
        })
        run.expect(
            "dismiss card drawn and unguarded",
            lambda st: bool(
                (card := notification_entry(st, dkey))
                and card.get("state") != "exiting"
                and not card.get("guarded")
            ),
        )
        run.settle()
        run.click(f"{zone}/{dkey}/close")
        got, _, hms = wait_push(time.perf_counter() + SETTLE_S, "card_dismiss")
        expected = f"Owner replied on the HUD (no ACK needed):\n{zone} key={dkey}: (dismissed)"
        if got != {"hookSpecificOutput": {"hookEventName": "PostToolBatch", "additionalContext": expected}}:
            raise ScenarioFailed("card_dismiss payload mismatch", {"expected": expected, "got": got})
        hook_pending_ms.append(hms)
        run.expect("dismiss card exited", lambda st: notification_entry(st, dkey) is None)

        # Subagent refusal + main delivery check
        run.click(f"{portal}/composer")
        run.expect("composer refocused", on(portal, lambda p: p["focus"] == "composer"))
        guard = "subagent-guard"
        run.type(guard)
        run.expect("guard echo", on(portal, lambda p: p["input"]["draft_chars"] == len(guard)))
        run.inj.key("Return")
        time.sleep(0.05)
        sub_got, _ = call_reply_hook(b'{"agent_id":"sub-1","tool_calls":[]}')
        if sub_got is not None:
            raise ScenarioFailed("subagent PostToolBatch received owner reply", sub_got)
        got, _, hms = wait_push(time.perf_counter() + SETTLE_S, "subagent_guard_main")
        expected = f"Owner replied on the HUD (no ACK needed):\n{portal}: {guard}"
        if got != {"hookSpecificOutput": {"hookEventName": "PostToolBatch", "additionalContext": expected}}:
            raise ScenarioFailed("subagent guard main delivery mismatch", {"expected": expected, "got": got})
        hook_pending_ms.append(hms)

        # Confirm adapter ACK left zero unacked input in hud_input
        leftover = tool_ok("hud_input", {"wait_ms": 0})
        if leftover.get("items"):
            raise ScenarioFailed("adapter left unacked input after hook delivery", leftover)

        send_hook("Stop", last_assistant_message=None)
        payload, summary = reply_push_latency_payload(
            run.injector, portal_push_ms, card_push_ms, hook_empty_ms, hook_pending_ms,
        )
        print(summary, flush=True)
        run.timeline.append({"t": round(time.monotonic(), 3), "step": "reply-latency-push", "reply_latency_push": payload})
        (run.out / "reply-latency-push.json").write_text(json.dumps(payload, indent=1), encoding="utf-8")


TEN_SESSION_COUNT = 10
TEN_SESSION_STACK_DEPTH = 5
TEN_SESSION_CARDS_TO_ANSWER = 3
TEN_SESSION_PORTALS_TO_REPLY = 3
TEN_SESSION_COST_SAMPLE_S = 2.5
# Canonical idle ceilings from check_idle_efficiency.py (120 wakeups / 60s = 2.0/s,
# 0 presents) plus explicit per-session allowances for N live sessions on Xvfb + llvmpipe.
TEN_SESSION_WAKEUPS_PER_SESSION_PER_S = 0.5
TEN_SESSION_PRESENTS_PER_SESSION = 0
TEN_SESSION_BASE_CPU_PCT = 5.0
TEN_SESSION_CPU_PCT_PER_SESSION = 1.0


def _valid_positive_rect(rect: object) -> bool:
    if not isinstance(rect, dict):
        return False
    for key in ("x", "y", "w", "h"):
        val = rect.get(key)
        if isinstance(val, bool) or not isinstance(val, (int, float)) or not math.isfinite(val):
            return False
    return float(rect["w"]) > 0.0 and float(rect["h"]) > 0.0


def rect_contains(outer: dict, inner: dict) -> bool:
    """True when `outer` completely covers (contains) non-empty `inner`."""
    if not (_valid_positive_rect(outer) and _valid_positive_rect(inner)):
        return False
    ox, oy, ow, oh = float(outer["x"]), float(outer["y"]), float(outer["w"]), float(outer["h"])
    ix, iy, iw, ih = float(inner["x"]), float(inner["y"]), float(inner["w"]), float(inner["h"])
    return ox <= ix and oy <= iy and ox + ow >= ix + iw and oy + oh >= iy + ih


def check_no_portal_covers_live_card(
    status: dict,
    *,
    display: int = 0,
    require_nonempty: bool = True,
) -> None:
    """Assert no visible portal rect on `display` fully covers any live notification card rect."""
    portals = [
        p for p in (status.get("portals") or [])
        if isinstance(p, dict)
        and (p.get("display") if p.get("display") is not None else 0) == display
    ]
    cards = [
        c for c in (status.get("notifications") or [])
        if isinstance(c, dict)
        and (c.get("display") if c.get("display") is not None else 0) == display
        and c.get("state") != "exiting"
    ]
    for portal in portals:
        if not _valid_positive_rect(portal.get("rect")):
            raise ScenarioFailed("malformed or non-positive portal rect on display", {
                "display": display, "portal": portal.get("s"), "rect": portal.get("rect"),
            })
    for card in cards:
        if not _valid_positive_rect(card.get("rect")):
            raise ScenarioFailed("malformed or non-positive live card rect on display", {
                "display": display, "card_key": card.get("key"), "rect": card.get("rect"),
            })
    if require_nonempty and (not portals or not cards):
        raise ScenarioFailed("expected visible portal(s) and live card(s) on display", {
            "display": display, "portal_count": len(portals), "card_count": len(cards),
        })
    for portal in portals:
        for card in cards:
            if rect_contains(portal["rect"], card["rect"]):
                raise ScenarioFailed(
                    "portal fully covers live notification card on primary display",
                    {
                        "display": display,
                        "portal": portal.get("s"),
                        "portal_rect": portal["rect"],
                        "card_key": card.get("key"),
                        "card_rect": card["rect"],
                    },
                )


def check_unanswered_cards_accounted(
    status: dict,
    *,
    live_expected_keys: set[str],
    displaced_keys: set[str],
    answered_keys: set[str],
    live_waiting_labels: set[str] | None = None,
    non_waiting_labels: set[str] | None = None,
    zone: str = "zone:notification-area",
) -> dict:
    """Verify every unanswered live card is drawn or counted in runtime holdings/roster."""
    if (live_expected_keys & displaced_keys) or (live_expected_keys & answered_keys) or (displaced_keys & answered_keys):
        raise ScenarioFailed("card accounting sets overlap", {
            "live": sorted(live_expected_keys),
            "displaced": sorted(displaced_keys),
            "answered": sorted(answered_keys),
        })
    drawn_keys = {
        c["key"]
        for c in (status.get("notifications") or [])
        if isinstance(c, dict) and c.get("s") == zone and c.get("state") != "exiting" and isinstance(c.get("key"), str)
    }
    if live_expected_keys and not drawn_keys:
        raise ScenarioFailed("zero live notification cards drawn while unanswered cards exist", {
            "live_expected": sorted(live_expected_keys),
            "notifications": status.get("notifications"),
        })
    unexpected_drawn = drawn_keys - live_expected_keys
    if unexpected_drawn:
        raise ScenarioFailed("unexpected or retired card drawn in notifications", {
            "unexpected_drawn": sorted(unexpected_drawn),
            "live_expected": sorted(live_expected_keys),
        })
    holdings = status.get("holdings")
    if (not isinstance(holdings, dict)
            or holdings.get("state") != "complete"
            or holdings.get("omitted_records") != 0):
        raise ScenarioFailed("holdings diagnostic incomplete for card accounting", {"holdings": holdings})
    held_count = 0
    for agent in holdings.get("agents") or []:
        for row in agent.get("surfaces") or []:
            if row.get("surface") == zone:
                held_count += int(row.get("count") or 0)
    if held_count != len(live_expected_keys) or held_count < len(drawn_keys):
        raise ScenarioFailed("unanswered cards not fully accounted in holdings", {
            "held_count": held_count,
            "expected_live_count": len(live_expected_keys),
            "drawn_keys": sorted(drawn_keys),
            "live_expected_keys": sorted(live_expected_keys),
        })
    if live_waiting_labels is not None or non_waiting_labels is not None:
        roster = ((status.get("dock") or {}).get("roster") or {}).get("rows")
        if not isinstance(roster, list):
            raise ScenarioFailed("dock.roster.rows missing for waiting-mark accounting", {
                "dock": status.get("dock"),
            })
        by_label = {
            r["session"]: r
            for r in roster
            if isinstance(r, dict) and isinstance(r.get("session"), str) and r["session"]
        }
        expected_labels = (live_waiting_labels or set()) | (non_waiting_labels or set())
        missing_rows = sorted(expected_labels - by_label.keys())
        if missing_rows:
            raise ScenarioFailed("expected session rows missing from dock.roster", {
                "missing_rows": missing_rows,
                "roster_rows": roster,
            })
        if live_waiting_labels is not None:
            missing_wait = sorted(
                label for label in live_waiting_labels
                if "waiting" not in (by_label[label].get("marks") or [])
            )
            if missing_wait:
                raise ScenarioFailed("live unanswered sessions missing dock.roster waiting mark", {
                    "missing_wait": missing_wait,
                    "roster_rows": roster,
                })
        if non_waiting_labels is not None:
            stale_wait = sorted(
                label for label in non_waiting_labels
                if "waiting" in (by_label[label].get("marks") or [])
            )
            if stale_wait:
                raise ScenarioFailed("answered or displaced sessions still marked waiting", {
                    "stale_wait": stale_wait,
                    "roster_rows": roster,
                })
    return {
        "drawn": sorted(drawn_keys),
        "retained_undrawn": held_count - len(drawn_keys),
        "held_count": held_count,
        "displaced": sorted(displaced_keys),
        "answered": sorted(answered_keys),
    }


def _normalize_input_item(item: dict) -> tuple[str, str, str | None]:
    kind = item.get("kind")
    surface = str(item.get("s") or "")
    if kind == "displaced" and surface == "zone:notification-area":
        return ("displaced", str(item.get("key") or ""), None)
    if surface.startswith("portal:") and kind is None:
        return ("portal", surface, item.get("text"))
    if surface == "zone:notification-area" and kind is None and item.get("action") is not None:
        return ("card", str(item.get("key") or ""), str(item.get("action")))
    return (f"other:{kind}", surface, item.get("text") or item.get("action"))


def _input_sort_key(entry: tuple[str, str, str | None]) -> tuple[str, str, str]:
    return (entry[0], entry[1], "" if entry[2] is None else str(entry[2]))


def check_session_input_isolation(
    received_by_session: dict[str, list[dict]],
    expected_by_session: dict[str, list[tuple[str, str, str | None]]],
) -> None:
    """Assert every card answer, portal reply, and displacement arrived ONLY at its owning session."""
    mismatches: dict[str, dict] = {}
    for label in sorted(received_by_session.keys() | expected_by_session.keys()):
        got = sorted((_normalize_input_item(item) for item in received_by_session.get(label, [])), key=_input_sort_key)
        want = sorted(expected_by_session.get(label, []), key=_input_sort_key)
        if got != want:
            mismatches[label] = {"expected": want, "received": got}
    if mismatches:
        raise ScenarioFailed("cross-session input isolation violated", {"mismatches": mismatches})


def _nonneg_int(mapping: object, key: str, path: str) -> int:
    if not isinstance(mapping, dict) or key not in mapping:
        raise ScenarioFailed(f"malformed cost_only payload: missing {path}", {"mapping": mapping})
    val = mapping[key]
    if type(val) is not int or val < 0:
        raise ScenarioFailed(f"malformed cost_only payload: {path} must be non-negative int", {"value": val})
    return val


def check_ten_session_cost(
    s0: dict,
    s1: dict,
    *,
    session_count: int = TEN_SESSION_COUNT,
    require_cpu: bool = True,
) -> dict:
    """Validate settled ?cost_only=1 deltas against idle-check ceilings + per-session allowance."""
    if not isinstance(s0, dict) or not isinstance(s1, dict):
        raise ScenarioFailed("invalid cost_only payload type", {
            "s0_type": type(s0).__name__, "s1_type": type(s1).__name__,
        })
    pid0, pid1 = s0.get("pid"), s1.get("pid")
    if type(pid0) is not int or pid0 <= 0 or type(pid1) is not int or pid1 <= 0 or pid0 != pid1:
        raise ScenarioFailed("HUD PID missing, invalid, or changed during cost sample", {
            "s0_pid": pid0, "s1_pid": pid1,
        })
    c0, c1 = s0.get("cost"), s1.get("cost")
    if not isinstance(c0, dict) or not isinstance(c1, dict):
        raise ScenarioFailed("missing cost block in /admin/status?cost_only=1", {"c0": c0, "c1": c1})

    m0 = _nonneg_int(c0, "sample_monotonic_us", "s0.cost.sample_monotonic_us")
    m1 = _nonneg_int(c1, "sample_monotonic_us", "s1.cost.sample_monotonic_us")
    dt_us = m1 - m0
    if dt_us <= 0:
        raise ScenarioFailed("cost sample_monotonic_us did not advance", {"dt_us": dt_us})
    dt_s = dt_us / 1e6

    cpu_pct: float | None = None
    raw_cpu0, raw_cpu1 = c0.get("cpu_us"), c1.get("cpu_us")
    if require_cpu or raw_cpu0 is not None or raw_cpu1 is not None:
        cpu0 = _nonneg_int(c0, "cpu_us", "s0.cost.cpu_us")
        cpu1 = _nonneg_int(c1, "cpu_us", "s1.cost.cpu_us")
        d_cpu_us = cpu1 - cpu0
        if d_cpu_us < 0:
            raise ScenarioFailed("cost cpu_us moved backwards", {"c0": cpu0, "c1": cpu1})
        cpu_pct = (d_cpu_us / dt_us) * 100.0

    w0, w1 = c0.get("wakeups"), c1.get("wakeups")
    if not isinstance(w0, dict) or not isinstance(w1, dict):
        raise ScenarioFailed("malformed cost_only payload: missing wakeups block", {"w0": w0, "w1": w1})
    dw: dict[str, int] = {}
    for key in ("main", "compositor", "raw_mouse", "excluded_os", "excluded_sampler"):
        v0 = _nonneg_int(w0, key, f"s0.cost.wakeups.{key}")
        v1 = _nonneg_int(w1, key, f"s1.cost.wakeups.{key}")
        delta = v1 - v0
        if delta < 0:
            raise ScenarioFailed(f"cost wakeups.{key} moved backwards", {"w0": v0, "w1": v1})
        dw[key] = delta

    p0, p1 = c0.get("presents"), c1.get("presents")
    if not isinstance(p0, dict) or not isinstance(p1, dict):
        raise ScenarioFailed("malformed cost_only payload: missing presents block", {"p0": p0, "p1": p1})
    pres0 = _nonneg_int(p0, "total", "s0.cost.presents.total")
    pres1 = _nonneg_int(p1, "total", "s1.cost.presents.total")
    gsub0 = _nonneg_int(c0, "gpu_submissions", "s0.cost.gpu_submissions")
    gsub1 = _nonneg_int(c1, "gpu_submissions", "s1.cost.gpu_submissions")
    sacq0 = _nonneg_int(c0, "surface_acquisitions", "s0.cost.surface_acquisitions")
    sacq1 = _nonneg_int(c1, "surface_acquisitions", "s1.cost.surface_acquisitions")
    d_presents = pres1 - pres0
    d_gpu_sub = gsub1 - gsub0
    d_surf_acq = sacq1 - sacq0
    if d_presents < 0 or d_gpu_sub < 0 or d_surf_acq < 0:
        raise ScenarioFailed("cost GPU/present counter moved backwards", {
            "d_presents": d_presents, "d_gpu_sub": d_gpu_sub, "d_surf_acq": d_surf_acq,
        })

    base_wakeup_rate = WAKEUP_CEILING / 60.0
    wakeup_rate_ceiling = base_wakeup_rate + TEN_SESSION_WAKEUPS_PER_SESSION_PER_S * session_count
    combined_wakeups = dw["main"] + dw["compositor"]
    combined_wakeup_rate = combined_wakeups / dt_s
    presents_ceiling = ZERO_GPU_CEILING + TEN_SESSION_PRESENTS_PER_SESSION * session_count
    cpu_pct_ceiling = TEN_SESSION_BASE_CPU_PCT + TEN_SESSION_CPU_PCT_PER_SESSION * session_count

    report = {
        "session_count": session_count,
        "seconds": round(dt_s, 3),
        "cpu_pct": None if cpu_pct is None else round(cpu_pct, 2),
        "working_set_bytes": c1.get("working_set_bytes"),
        "private_bytes": c1.get("private_bytes"),
        "threads": c1.get("threads"),
        "wakeups": dw,
        "combined_wakeups": combined_wakeups,
        "combined_wakeups_per_s": round(combined_wakeup_rate, 2),
        "presents_total": d_presents,
        "gpu_submissions": d_gpu_sub,
        "surface_acquisitions": d_surf_acq,
        "ceilings": {
            "base_wakeups_per_s": base_wakeup_rate,
            "per_session_wakeups_per_s": TEN_SESSION_WAKEUPS_PER_SESSION_PER_S,
            "combined_wakeups_per_s": wakeup_rate_ceiling,
            "base_presents": ZERO_GPU_CEILING,
            "per_session_presents": TEN_SESSION_PRESENTS_PER_SESSION,
            "presents_total": presents_ceiling,
            "gpu_submissions": ZERO_GPU_CEILING,
            "surface_acquisitions": ZERO_GPU_CEILING,
            "base_cpu_pct": TEN_SESSION_BASE_CPU_PCT,
            "per_session_cpu_pct": TEN_SESSION_CPU_PCT_PER_SESSION,
            "cpu_pct": cpu_pct_ceiling,
        },
    }
    failures = []
    if combined_wakeup_rate > wakeup_rate_ceiling:
        failures.append(f"combined wakeups/s {combined_wakeup_rate:.2f} > ceiling {wakeup_rate_ceiling:.2f}")
    if d_presents > presents_ceiling:
        failures.append(f"presents {d_presents} > ceiling {presents_ceiling}")
    if d_gpu_sub > ZERO_GPU_CEILING:
        failures.append(f"gpu_submissions {d_gpu_sub} > ceiling {ZERO_GPU_CEILING}")
    if d_surf_acq > ZERO_GPU_CEILING:
        failures.append(f"surface_acquisitions {d_surf_acq} > ceiling {ZERO_GPU_CEILING}")
    if cpu_pct is not None and cpu_pct > cpu_pct_ceiling:
        failures.append(f"cpu_pct {cpu_pct:.2f}% > ceiling {cpu_pct_ceiling:.2f}%")
    if failures:
        raise ScenarioFailed("10-session cost exceeded ceiling: " + "; ".join(failures), report)
    return report


def _ensure_drawer_clears_notification_column(run: Run, surface: str) -> None:
    """Position/narrow the drawer width-only when needed so it clears the notification column."""
    st = run.scene()
    displays = st.get("displays") or []
    display_w = int(displays[0]["width"]) if displays and displays[0].get("width") else SCREEN[0]
    notif_x = int(display_w * 0.75)
    portal = portal_entry(st, surface)
    if portal is None or not _valid_positive_rect(portal.get("rect")):
        raise ScenarioFailed(f"{surface} missing valid rect", {"portal": portal})
    rect = portal["rect"]
    if rect["x"] + rect["w"] <= notif_x:
        return

    # If a prior scenario dragged the drawer right, pull its header back toward x=0 first.
    if rect["x"] > 32:
        hx, hy = resolve_target(st, f"{surface}/header")
        target_x = max(1, hx - int(rect["x"]))
        run.drag((hx, hy), (target_x, hy))
        st = run.settle()
        rect = portal_entry(st, surface)["rect"]
        if rect["x"] + rect["w"] <= notif_x:
            return

    # Narrow width-only via Ctrl+Shift+Left (requires non-composer portal focus)
    # so we never crush height if an earlier scenario already shrank the drawer.
    run.click(f"{surface}/output")
    run.expect(f"{surface} output focused for width resize", on(surface, lambda p: p["focus"] == "tile"))
    for _ in range(32):
        if rect["x"] + rect["w"] <= notif_x:
            break
        prev_w = rect["w"]
        run.key("ctrl+shift+Left")
        try:
            st = run.expect(
                f"{surface} narrowed toward notification column",
                on(surface, lambda p, w=prev_w: p["rect"]["w"] < w),
                timeout_s=1.5,
            )
        except ScenarioFailed:
            st = run.scene()
            rect = portal_entry(st, surface)["rect"]
            break
        rect = portal_entry(st, surface)["rect"]
    run.settle()
    if rect["x"] + rect["w"] > notif_x:
        raise ScenarioFailed("drawer could not clear notification column on primary display", {
            "surface": surface, "rect": rect, "notif_x": notif_x,
        })


def scenario_ten_session_load(run: Run) -> None:
    """hud-ywji8.9 Tier L: 10 scoped stdio adapters under concurrent portal, card, and dock load.

    Each adapter attaches a portal, publishes a question card and a dock
    progress widget; the owner answers cards and replies to portals. Verifies
    cross-session input isolation, unanswered card accounting, non-covering
    portal geometry, and settled cost ceilings.
    """
    zone = "zone:notification-area"
    labels = [f"load-{i:02d}" for i in range(TEN_SESSION_COUNT)]
    portals = {label: f"portal:g-{label}" for label in labels}
    card_keys = {label: f"g-card-{label}" for label in labels}
    callbacks = {label: f"g-cb-{label}" for label in labels}
    owner_by_card = {card_keys[label]: label for label in labels}
    owner_by_portal = {portals[label]: label for label in labels}

    with ExitStack() as stack:
        adapters: dict[str, Callable[[str, dict], dict]] = {}
        for label in labels:
            env = stack.enter_context(stdio_environment(run, label))
            _, tool_ok = stack.enter_context(stdio_adapter(env))
            adapters[label] = tool_ok

        run.glide(1, 1)  # keep newly arriving cards out from under the resting pointer

        # Attach session 0's portal first and conditionally clear the top-right
        # notification column on Xvfb's 1280x800 viewport without crushing height
        # if a prior scenario already resized or moved the shared drawer.
        first_label = labels[0]
        first_portal = portals[first_label]
        run.mark()
        adapters[first_label]("hud_publish", {
            "surface": first_portal,
            "content": f"{first_label} ready",
            "expects_reply": True,
            "ttl_ms": 0,
        })
        run.expect(f"{first_portal} drawn", on(first_portal, lambda p: p["output"]["at_tail"]))
        _ensure_drawer_clears_notification_column(run, first_portal)

        # Attach the remaining 9 portals; the drawer must keep its bounds and
        # never spawn a separate portal covering the notification column.
        for label in labels[1:]:
            adapters[label]("hud_publish", {
                "surface": portals[label],
                "content": f"{label} ready",
                "expects_reply": True,
                "ttl_ms": 0,
            })

        # Each of the 10 sessions publishes its own dock progress bar and question card.
        for idx, label in enumerate(labels):
            adapters[label]("hud_publish", {
                "surface": "dock:progress-bar",
                "ttl_ms": 60_000,
                "params": {"label": f"Load {idx:02d}", "progress": round((idx + 1) / TEN_SESSION_COUNT, 2)},
            })
            run.mark()
            adapters[label]("hud_publish", {
                "surface": zone,
                "key": card_keys[label],
                "ttl_ms": 0,
                "content": {
                    "body": f"Question from {label}",
                    "actions": [{"label": f"Pick {idx:02d}", "callback_id": callbacks[label]}],
                },
            })

        # Verify all 10 scoped sessions and all 10 dock progress rows are live.
        peak_status = run.expect(
            "all 10 scoped sessions and dock rows live",
            lambda st: (
                set(labels).issubset({s.get("label") for s in (st.get("sessions") or []) if s.get("label")})
                and (st.get("dock") or {}).get("rows") == TEN_SESSION_COUNT
                and len(st.get("notifications") or []) >= 1
            ),
            timeout_s=10.0,
        )
        peak_status = run.settle()

        # Stack depth is 5: publishing 10 question cards keeps the newest 5 live
        # and displaces the oldest 5 with explicit `displaced` receipts.
        displaced_labels = set(labels[: TEN_SESSION_COUNT - TEN_SESSION_STACK_DEPTH])
        live_labels = set(labels[TEN_SESSION_COUNT - TEN_SESSION_STACK_DEPTH :])
        displaced_keys = {card_keys[label] for label in displaced_labels}
        live_keys = {card_keys[label] for label in live_labels}

        check_no_portal_covers_live_card(peak_status)
        peak_accounting = check_unanswered_cards_accounted(
            peak_status,
            live_expected_keys=live_keys,
            displaced_keys=displaced_keys,
            answered_keys=set(),
            live_waiting_labels=live_labels,
            non_waiting_labels=displaced_labels,
            zone=zone,
        )

        # Owner answers 3 visible live cards via real mouse clicks.
        answered_labels: list[str] = []
        answered_keys: set[str] = set()
        for step_idx in range(TEN_SESSION_CARDS_TO_ANSWER):
            run.glide(1, 1)
            ready = run.expect(
                f"unguarded live card available for answer {step_idx + 1}",
                lambda st: any(
                    c.get("s") == zone
                    and c.get("state") != "exiting"
                    and not c.get("guarded")
                    and c.get("key") in live_keys
                    for c in (st.get("notifications") or [])
                ),
            )
            check_no_portal_covers_live_card(ready)
            target_card = next(
                c for c in ready["notifications"]
                if c.get("s") == zone and c.get("state") != "exiting"
                and not c.get("guarded") and c.get("key") in live_keys
            )
            key = target_card["key"]
            owner = owner_by_card[key]
            run.click(f"{zone}/{key}/0")
            run.expect(f"answered card {key} leaves stack", lambda st, k=key: notification_entry(st, k) is None)
            live_keys.remove(key)
            live_labels.remove(owner)
            answered_keys.add(key)
            answered_labels.append(owner)

        post_answer_status = run.settle()
        check_no_portal_covers_live_card(post_answer_status)
        post_answer_accounting = check_unanswered_cards_accounted(
            post_answer_status,
            live_expected_keys=live_keys,
            displaced_keys=displaced_keys,
            answered_keys=answered_keys,
            live_waiting_labels=live_labels,
            non_waiting_labels=displaced_labels | set(answered_labels),
            zone=zone,
        )

        # Owner replies to 3 distinct portals using real clicks, tab switching, and typing.
        replied_portals: list[tuple[str, str, str]] = []  # (label, portal, reply_text)
        seen_portals: set[str] = set()
        for step_idx in range(TEN_SESSION_PORTALS_TO_REPLY):
            if step_idx > 0:
                prev_surface = replied_portals[-1][1]
                run.key("ctrl+k")
                switched = run.expect(
                    f"Ctrl+K switches single drawer away from {prev_surface}",
                    lambda st, prev=prev_surface: bool(
                        (ps := st.get("portals") or [])
                        and len(ps) == 1
                        and ps[0].get("s") in owner_by_portal
                        and ps[0].get("s") != prev
                    ),
                )
                check_no_portal_covers_live_card(switched)
                ps = switched.get("portals") or []
                if len(ps) != 1:
                    raise ScenarioFailed("expected exactly one visible drawer portal", {"portals": ps})
                active_surface = ps[0]["s"]
            else:
                st_now = run.scene()
                check_no_portal_covers_live_card(st_now)
                ps = st_now.get("portals") or []
                if len(ps) != 1:
                    raise ScenarioFailed("expected exactly one visible drawer portal", {"portals": ps})
                active_surface = ps[0]["s"]
            if active_surface in seen_portals or active_surface not in owner_by_portal:
                raise ScenarioFailed("expected a distinct load portal in drawer", {
                    "active_surface": active_surface, "seen": sorted(seen_portals),
                })
            seen_portals.add(active_surface)
            owner = owner_by_portal[active_surface]
            run.click(f"{active_surface}/composer")
            run.expect(f"{active_surface} composer focused", on(active_surface, lambda p: p["focus"] == "composer"))
            reply_text = f"reply-{owner}-{step_idx}"
            run.type(reply_text)
            run.expect(
                f"{active_surface} draft echoed",
                on(active_surface, lambda p, n=len(reply_text): p["input"]["draft_chars"] == n),
            )
            run.key("Return")
            run.expect(
                f"{active_surface} draft submitted",
                on(active_surface, lambda p: p["input"]["draft_chars"] == 0),
            )
            replied_portals.append((owner, active_surface, reply_text))

        # Build exact per-session expectations and verify strict isolation across all 10 adapters.
        expected_by_session: dict[str, list[tuple[str, str, str | None]]] = {label: [] for label in labels}
        for label in displaced_labels:
            expected_by_session[label].append(("displaced", card_keys[label], None))
        for label in answered_labels:
            expected_by_session[label].append(("card", card_keys[label], callbacks[label]))
        for label, surface, text in replied_portals:
            expected_by_session[label].append(("portal", surface, text))

        received_by_session: dict[str, list[dict]] = {}
        for label in labels:
            want_n = len(expected_by_session[label])
            items: list[dict] = []
            deadline = time.monotonic() + (SETTLE_S if want_n else 0.0)
            while True:
                wait_ms = int(max(0.0, min(deadline - time.monotonic(), 1.0)) * 1000) if len(items) < want_n else 0
                reply = adapters[label]("hud_input", {"wait_ms": wait_ms, "max_items": 20})
                batch = reply.get("items") or []
                if batch:
                    adapters[label]("hud_input", {"ack": [i["id"] for i in batch]})
                    items.extend(batch)
                if len(items) >= want_n or time.monotonic() >= deadline:
                    break
            # Drain once more non-blocking to catch any late/duplicate/foreign delivery.
            extra = adapters[label]("hud_input", {"wait_ms": 0, "max_items": 20}).get("items") or []
            if extra:
                adapters[label]("hud_input", {"ack": [i["id"] for i in extra]})
                items.extend(extra)
            received_by_session[label] = items

        unscoped_stray = run.inputs(wait_ms=0)
        if unscoped_stray:
            raise ScenarioFailed("unscoped caller received scoped session input", {"items": unscoped_stray})
        check_session_input_isolation(received_by_session, expected_by_session)

        # Unfocus composer (stops caret blink), park pointer, observe writing-cue
        # quiescence via /admin/status, settle, then sample ?cost_only=1.
        run.key("Escape")
        run.glide(1, 1)
        run.expect(
            "drawer composer unfocused and writing cues cleared before quiet cost sample",
            lambda st: bool(st.get("portals")) and all(
                p.get("focus") != "composer"
                and (p.get("output") or {}).get("writing_caret") is False
                and "⋯ writing" not in (p.get("header_text") or "")
                for p in st["portals"]
            ),
            timeout_s=SETTLE_S,
        )
        settled_status = run.settle()
        check_no_portal_covers_live_card(settled_status)

        cost_before = run.cost_only()
        time.sleep(TEN_SESSION_COST_SAMPLE_S)
        cost_after = run.cost_only()
        cost_report = check_ten_session_cost(cost_before, cost_after, session_count=TEN_SESSION_COUNT)

        payload = {
            "sessions": TEN_SESSION_COUNT,
            "peak_card_accounting": peak_accounting,
            "post_answer_card_accounting": post_answer_accounting,
            "answered_cards": [card_keys[label] for label in answered_labels],
            "replied_portals": [surface for _, surface, _ in replied_portals],
            "cost": cost_report,
        }
        summary = (
            f"ten-session-load: sessions={TEN_SESSION_COUNT} answered={len(answered_labels)} "
            f"replied={len(replied_portals)} live_cards={post_answer_accounting['held_count']} "
            f"wakeups/s={cost_report['combined_wakeups_per_s']:.2f} "
            f"presents={cost_report['presents_total']} cpu={cost_report['cpu_pct']}%"
        )
        print(summary, flush=True)
        run.timeline.append({"t": round(time.monotonic(), 3), "step": "ten-session-load", "ten_session_load": payload})
        (run.out / "ten-session-load.json").write_text(json.dumps(payload, indent=1), encoding="utf-8")

    # After ExitStack closes all 10 adapters (DELETE /mcp), verify clean teardown.
    run.expect(
        "all 10 load sessions and cards released on adapter exit",
        lambda st: (
            not (set(labels) & {s.get("label") for s in (st.get("sessions") or []) if s.get("label")})
            and not any(c.get("key") in owner_by_card for c in (st.get("notifications") or []))
        ),
        timeout_s=5.0,
    )


# Windows only: they need Win32 foreground/edit-control access or global hotkeys.
OVERLAY_SCENARIOS = ("tray", "go-to-session", "overlay-pointer", "tray-answer", "overlay-shell",
                     "overlay-topmost-drift")
TIER_W_ONLY = {*OVERLAY_SCENARIOS, "no-focus-steal", "safe-mode", "capture-exclusion", "pairing-card-copy"}
TIER_L_ONLY = {"reply-latency-push", "ten-session-load"}

SCENARIOS: dict[str, Callable[[Run], None]] = {
    "output-anchor": scenario_output_anchor,          # 1
    "independent-scroll": scenario_independent_scroll,  # 2
    "unread": scenario_unread,                        # 3
    "jump-to-latest": scenario_jump_to_latest,        # 4
    "badge-opaque": scenario_badge_opaque,            # 5
    "composer": scenario_composer,                    # 6
    "drawer": scenario_drawer,
    "keyboard": scenario_keyboard,                    # 7
    "card-click": scenario_card_click,
    "card-keyboard": scenario_card_keyboard,
    "card-hold": scenario_card_hold,
    "press-guard": scenario_press_guard,
    "card-dismiss": scenario_card_dismiss,
    "foreign-publisher": scenario_foreign_publisher,
    "sessions": scenario_sessions,
    "dock-roster": scenario_dock_roster,
    "held-press": scenario_held_press,
    "press-hold": scenario_press_hold,
    "card-link": scenario_card_link,
    "card-copy": scenario_card_copy,
    "pairing-card-copy": scenario_pairing_card_copy,  # tier W, informational
    "card-reply": scenario_card_reply,
    "card-reveal": scenario_card_reveal,
    "stack-trim": scenario_stack_trim,
    "portal-reading": scenario_portal_reading,
    "widget-hover": scenario_widget_hover,
    "drag-alignment": scenario_drag_alignment,        # 8
    "drag-release": scenario_drag_release,            # 9
    "writing": scenario_writing,
    "dismiss": scenario_dismiss,
    "lifecycle": scenario_lifecycle,                  # 13
    "resize-hotkey": scenario_resize_hotkey,          # 16
    "unicode-typing": scenario_unicode_typing,
    "reply-latency-poll": scenario_reply_latency_poll,
    "reply-latency-push": scenario_reply_latency_push,
    "ten-session-load": scenario_ten_session_load,
    "go-to-session": scenario_go_to_session,          # tier W, overlay only
    "no-focus-steal": scenario_no_focus_steal,        # 10 (tier W)
    "tray": scenario_tray,                            # tier W, overlay only
    "tray-answer": scenario_tray_answer,              # tier W, overlay only, informational
    "overlay-pointer": scenario_overlay_pointer,      # 11 (tier W, overlay only)
    "overlay-shell": scenario_overlay_shell,          # tier W, overlay only, informational
    "overlay-topmost-drift": scenario_overlay_topmost_drift,  # tier W, overlay only, informational
    "safe-mode": scenario_safe_mode,                  # 12 (tier W)
    "capture-exclusion": scenario_capture_exclusion,  # tier W, informational (restarts the HUD twice)
    "restart": scenario_restart,                      # 14 (last: replaces the HUD)
}


# ── Runner ───────────────────────────────────────────────────────────────────


LINK_SCENARIOS = ("portal-reading", "card-link")  # each launches a real browser handoff


def git_sha() -> str:
    try:
        return subprocess.run(["git", "rev-parse", "--short=12", "HEAD"], cwd=REPO, capture_output=True,
                              text=True, check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return "unknown"


EXPLICIT_SCENARIOS = {
    DOCK_TOOLTIP_SCENARIO: scenario_dock_countdown_tooltip,
    DOCK_PROGRESS_SCENARIO: scenario_dock_progress_hover,
}


def run_scenarios(run: Run, names: list[str]) -> list[dict]:
    results = []
    for name in names:
        run.step(f"begin {name}")
        started = time.monotonic()
        explicit = name in EXPLICIT_SCENARIOS
        scenario = EXPLICIT_SCENARIOS[name] if explicit else SCENARIOS[name]
        if name == DOCK_PROGRESS_SCENARIO and run.injector == "sendinput":
            scenario = scenario_windows_dock_progress_hover
        if not explicit:
            run.snapshot(f"{name}.before")
        result = {"scenario": name, "doc": (scenario.__doc__ or "").strip()}
        try:
            scenario(run)
            result["outcome"] = "PASS"
        except ScenarioFailed as failure:
            result.update(outcome="FAIL", step=failure.step, last=failure.last)
        except Refused as err:
            # Keep every earlier outcome: the timeline and summary must not
            # collapse to 0/0 because a later guard refused .
            result.update(outcome="FAIL", step=f"refused: {err}", last=None,
                          seconds=round(time.monotonic() - started, 2))
            results.append(result)
            err.results = results
            raise
        except subprocess.CalledProcessError as err:
            stderr = "" if explicit else err.stderr or ""
            if isinstance(stderr, bytes):
                stderr = stderr.decode("utf-8", errors="replace")
            program = err.cmd[0] if isinstance(err.cmd, (list, tuple)) else "command"
            result.update(outcome="FAIL", step=f"CalledProcessError: {program} exited {err.returncode}",
                          last={"exit_code": err.returncode, "stderr": stderr[-4096:]})
        except Exception as err:  # noqa: BLE001 - every scenario reports, the run continues
            step = type(err).__name__ if explicit else f"{type(err).__name__}: {err}"
            result.update(outcome="FAIL", step=step, last=None)
        result["seconds"] = round(time.monotonic() - started, 2)
        if not explicit and result["outcome"] == "FAIL":
            try:
                run.screen_grab(f"{name}.after")
            except Exception as err:  # noqa: BLE001 - retain the original scenario failure
                result["diagnostic_error"] = f"{type(err).__name__}: {err}"
        if not explicit:
            try:
                run.snapshot(f"{name}.after")
                stray = run.clear_publications()
                if stray and result["outcome"] == "PASS":
                    result.update(outcome="FAIL", step="input nobody took (duplicate or stray submit)",
                                  last={"items": [i.get("text") for i in stray]})
            except (AssertionError, RequestFailure) as err:
                result.setdefault("cleanup", str(err))
            if isinstance(run.inj, XTest):
                try:
                    run.inj.restore_unicode_keymap()
                except (Refused, subprocess.SubprocessError, OSError) as err:
                    result.setdefault("cleanup", str(err))
        result["artifacts"] = f"{name}.*" if explicit else str(run.out / name) + ".*"
        results.append(result)
        line = f"{result['outcome']}  {name} ({result['seconds']}s)"
        if result["outcome"] == "FAIL":
            line += (f"\n      step: {result['step']}\n      last: {json.dumps(result['last'])[:600]}"
                     f"\n      artifacts: {result['artifacts']}")
        print(line, flush=True)
    return results


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--exe", type=Path, help="the tze_hud binary to own (required to run)")
    parser.add_argument("--injector", choices=("xtest", "sendinput"), default="sendinput" if WINDOWS else "xtest",
                        help="xtest: private Xvfb (Linux); sendinput: Win32 on a CI VM only")
    parser.add_argument("--window-mode", choices=("fullscreen", "overlay"), default="fullscreen")
    parser.add_argument("--out", type=Path, help="artifact dir (default test_results/gestures/<sha>/<run>)")
    parser.add_argument("--list", action="store_true", help="list scenarios and exit")
    parser.add_argument("--mouse-receipt-diagnostics", action="store_true",
                        help="retain optional scoped existing mouse DEBUG logs; does not change gesture verdicts")
    parser.add_argument("--required", type=required_names, metavar="NAMES",
                        help="comma-separated scenarios whose failure fails the run; the rest become "
                             "informational (listed, exit 0). Without it every scenario is required.")
    parser.add_argument("--expected-dock-build-sha", metavar="SHA",
                        help="required full executable source commit for an opt-in dock witness")
    parser.add_argument("scenarios", nargs="*", help="scenario names (default: standard scenarios)")
    args = parser.parse_args(argv)
    if args.list:
        available = SCENARIOS | EXPLICIT_SCENARIOS if sys.platform == "linux" else SCENARIOS
        for name, fn in available.items():
            print(f"{name:20} {(fn.__doc__ or '').strip().splitlines()[0]}")
        return 0
    if args.exe is None:
        parser.error("--exe is required to run scenarios")
    named = args.scenarios + (args.required or [])
    dock_scenario = next((name for name in named if name in EXPLICIT_SCENARIOS), None)
    dock_witness = dock_scenario is not None
    windows_dock = (dock_scenario == DOCK_PROGRESS_SCENARIO and WINDOWS and args.injector == "sendinput")
    linux_dock = sys.platform == "linux" and args.injector == "xtest"
    if dock_witness and (
        not (linux_dock or windows_dock) or args.window_mode != "fullscreen"
        or args.scenarios != [dock_scenario] or args.mouse_receipt_diagnostics
        or args.required not in (None, [dock_scenario])
        or not re.fullmatch(r"[0-9a-f]{40}", args.expected_dock_build_sha or "")
    ):
        parser.error(f"{dock_scenario} must run alone and required, in fullscreen with --expected-dock-build-sha "
                     "(Linux XTEST or Windows SendInput for dock progress)")
    if args.expected_dock_build_sha and not dock_witness:
        parser.error("--expected-dock-build-sha requires an explicit dock witness")
    unknown = [n for n in named if n not in SCENARIOS and n not in EXPLICIT_SCENARIOS]
    if unknown:
        parser.error(f"unknown scenario(s): {', '.join(unknown)}; see --list")
    if (args.injector == "sendinput") != WINDOWS:
        parser.error(f"--injector {args.injector} does not run on {sys.platform}")
    tier_w = args.injector == "sendinput"
    if not tier_w and TIER_W_ONLY.intersection(args.scenarios):
        parser.error(f"{', '.join(sorted(TIER_W_ONLY))} run only with --injector sendinput")
    if tier_w and TIER_L_ONLY.intersection(args.scenarios):
        parser.error(f"{', '.join(sorted(TIER_L_ONLY))} run only with --injector xtest (Linux stdio adapter)")
    if args.window_mode == "overlay" and not tier_w:
        parser.error("overlay gestures require --injector sendinput")
    overlay_names = OVERLAY_SCENARIOS
    if args.scenarios and any((n in overlay_names) != (args.window_mode == "overlay") for n in args.scenarios):
        parser.error(f"{', '.join(sorted(overlay_names))} require --window-mode overlay; "
                     "other scenarios require fullscreen")
    names = args.scenarios or [n for n in SCENARIOS
                               if (tier_w or n not in TIER_W_ONLY)
                               and (not tier_w or n not in TIER_L_ONLY)
                               and ((n in overlay_names) == (args.window_mode == "overlay"))]
    # Real link handoffs ("portal-reading", "card-link") can let a browser take
    # the foreground seconds later, so they run after everything else that
    # injects input. "restart" replaces the HUD and only uses MCP; it stays last.
    # "overlay-shell" may switch the runner's desktop, so it runs last in overlay mode.
    # Before those, required scenarios run first in the fresh HUD and
    # informational ones follow in the same boot. A list naming the other window
    # mode's scenarios only gates the ones this invocation runs.
    trailing = [n for n in LINK_SCENARIOS + ("overlay-shell", "restart") if n in names]
    required = set(names) if args.required is None else set(args.required).intersection(names)
    names = ([n for n in names if n in required and n not in trailing]
             + [n for n in names if n not in required and n not in trailing] + trailing)
    sha = git_sha()
    # The pid keeps parallel runs started in the same second apart.
    out = args.out or REPO / "test_results/gestures" / sha / f"{time.strftime('%Y%m%dT%H%M%S')}-{os.getpid()}"
    out.mkdir(parents=True, exist_ok=not dock_witness)
    run = Run(exe=args.exe.resolve(), out=out, injector=args.injector, window_mode=args.window_mode,
              go_to_probe="go-to-session" in names, roster_probe="dock-roster" in names,
              dock_build_sha=args.expected_dock_build_sha,
              dock_scenario=dock_scenario or DOCK_TOOLTIP_SCENARIO)
    if args.mouse_receipt_diagnostics:
        run.mouse_receipts = MouseReceiptCapture(out)
    started = time.monotonic()
    results: list[dict] = []
    failure = None
    partial_button_batch = False
    screen = None if windows_dock else SCREEN
    try:
        run.start()
        status = run.status()
        if windows_dock:
            screen = WIN.screen_size()
        if args.mouse_receipt_diagnostics:
            run.mouse_receipts.observe(status, run.pid)
        # Gesture scenarios read desktop pixels: a HUD excluded from capture
        # would make every pixel check vacuous.
        if (status.get("capture_exclusion") or {}).get("on"):
            raise Refused("Hide from screen capture is on; gesture scenarios read desktop pixels")
        # Tier W (informational per hud-ljhku.16): fail loudly before running
        # scenarios if Windows reports the owner away (e.g. virtual display off),
        # which would hold answer-window cards instead of presenting them.
        if tier_w:
            owner_away = status.get("owner_away")
            if not isinstance(owner_away, dict) or owner_away.get("away") is not False:
                raise Refused(
                    f"Windows owner_away is not clear before gesture scenarios (owner_away={owner_away!r}); "
                    "answer-window cards would hold instead of presenting"
                )
        run.step(f"owned HUD pid {run.pid} on display {run.display or 'primary'} via {args.injector}")
        results = run_scenarios(run, names)
        unacked = 0 if dock_witness else run.smoke.ok("hud_input", {"max_items": 0}).get("remaining", 0)
        if unacked:
            failure = f"{unacked} un-acked hud_input item(s) at exit"
    except Refused as err:
        failure = "private dock guard refused" if dock_witness else f"refused: {err}"
        partial_button_batch = isinstance(err, PartialButtonBatch)
        results = getattr(err, "results", results)
    except Exception as err:  # noqa: BLE001
        failure = (f"harness: {type(err).__name__}" if dock_witness
                   else f"harness: {type(err).__name__}: {err}")
    finally:
        if args.mouse_receipt_diagnostics:
            run.mouse_receipts.end_interval()
        survivors = run.stop() if run.home else []
        if survivors:
            failure = (failure + "; " if failure else "") + "left running: " + ", ".join(survivors)
        timeline = {
            "sha": sha, "profile": run.exe.parent.name,
            "exe": run.exe.name if dock_witness else str(run.exe),
            "injector": args.injector, "window_mode": args.window_mode, "screen": screen,
            "display": run.display, "mcp_port": run.port,
            "geometry": (status.get("displays") if "status" in locals() else None),
            "theme_scale": ({k: status.get(k) for k in ("theme", "ui_scale") if k in status} if "status" in locals() else None),
            "seconds": round(time.monotonic() - started, 2), "results": results, "failure": failure,
            "required": sorted(required),
            "steps": run.timeline,
            "sendinput_calls": getattr(run.inj, "calls", None) if args.injector == "sendinput" else None,
        }
        if args.mouse_receipt_diagnostics:
            timeline["mouse_receipts"] = run.mouse_receipts.finish(run.owned_pids, survivors)
        if dock_witness:
            cleanup = {"hud_reaped": run.hud is None or run.hud.poll() is not None,
                       "xvfb_reaped": run.xvfb is None or run.xvfb.poll() is not None,
                       "scratch_removed": all(p is None or not p.exists() for p in (run.home, run.config_dir))}
            timeline["dock_cleanup"] = cleanup
            if not all(cleanup.values()) or survivors:
                failure = failure or "private dock process or scratch cleanup failed"
                timeline["failure"] = failure
                for result in results:
                    if result["outcome"] == "PASS":
                        result.update(outcome="FAIL", step=failure, last=None)
        (out / "timeline.json").write_text(json.dumps(timeline, indent=1))
        if not dock_witness and run.log and run.log.exists():
            tail = run.log.read_text(errors="replace").splitlines()[-200:]
            (out / "hud.log.tail").write_text("\n".join(tail))
    for result in results:
        result["required"] = result["scenario"] in required
    passed = sum(r["outcome"] == "PASS" for r in results)
    print(f"{passed}/{len(results)} scenarios passed in {time.monotonic() - started:.1f}s; artifacts: {out}")
    if failure:
        print(f"FAIL harness: {failure}")
    verdict = gate_verdict(results, required, failure)
    verdict["partial_button_batch"] = partial_button_batch
    (out / "verdict.json").write_text(json.dumps(verdict, indent=1))
    write_step_summary(args.injector, results, failure, passed, time.monotonic() - started, verdict)
    return 1 if verdict["blocking"] else 0


def required_names(value: str) -> list[str]:
    return [name for name in (part.strip() for part in value.split(",")) if name]


def gate_verdict(results: list[dict], required: set[str], failure: str | None) -> dict:
    """Which failures block: a failed required scenario, or a harness failure
    (refusal, crash, leftover process) that left a required scenario without a
    PASS. A harness failure after every required scenario passed, such as an
    informational link scenario losing the foreground, does not block.
    Informational failures never do."""
    outcomes = {r["scenario"]: r["outcome"] for r in results}
    required_failed = sorted(n for n in required if outcomes.get(n) == "FAIL")
    required_unproven = sorted(n for n in required if outcomes.get(n) not in ("PASS", "FAIL"))
    informational_failed = [r["scenario"] for r in results
                            if r["scenario"] not in required and r["outcome"] != "PASS"]
    blocking = bool(required_failed) or (failure is not None and bool(required_unproven))
    return {"required": sorted(required), "required_failed": required_failed,
            "required_unproven": required_unproven, "informational_failed": informational_failed,
            "harness_failure": failure, "blocking": blocking}


def write_step_summary(injector: str, results: list[dict], failure: str | None, passed: int, seconds: float,
                       verdict: dict | None = None) -> None:
    """A GitHub step summary table, so a dispatching agent reads outcomes without the artifact."""
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if not path:
        return
    rows = [f"## Gesture scenarios ({injector}): {passed}/{len(results)} passed in {seconds:.0f}s", "",
            "| scenario | gate | outcome | s | failing step |", "|---|---|---|---|---|"]
    rows += [f"| {r['scenario']} | {'required' if r.get('required', True) else 'info'} | {r['outcome']} "
             f"| {r['seconds']} | {r.get('step', '')} |" for r in results]
    if failure:
        rows += ["", f"**harness:** {failure}"]
    if verdict and verdict["required_failed"]:
        rows += ["", f"**required failed:** {', '.join(verdict['required_failed'])}"]
    if verdict and verdict["informational_failed"]:
        rows += ["", f"Informational failures (do not fail the job): {', '.join(verdict['informational_failed'])}"]
    with open(path, "a", encoding="utf-8") as fh:
        fh.write("\n".join(rows) + "\n")


if __name__ == "__main__":
    sys.exit(main())
