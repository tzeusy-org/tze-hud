"""Unit tests for the gesture harness guards and target resolution."""

from __future__ import annotations

import sys
import copy
import contextlib
import ctypes
import hashlib
import importlib.util
import io
import json
import socket
import tempfile
import time
import tomllib
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import hud_gestures as g  # noqa: E402
import hud_x11_capture as x11  # noqa: E402
import windows_overlay_gestures as overlay  # noqa: E402
from windows_smoke import wait_until  # noqa: E402

STATUS = {
    "pid": 4242,
    "displays": [{"x": 0, "y": 0, "width": 800, "height": 600, "primary": True}],
    "portals": [
        {
            "s": "portal:demo",
            "rect": {"x": 100, "y": 50, "w": 600, "h": 400},
            "panes": {
                "header": {"x": 100, "y": 50, "w": 600, "h": 40},
                "output": {"x": 400, "y": 90, "w": 300, "h": 360},
                "composer": {"x": 100, "y": 90, "w": 295, "h": 360},
                "unread_badge": None,
                "close": {"x": 676, "y": 50, "w": 24, "h": 24},
            },
        }
    ],
}
STATUS["notifications"] = [{
    "s": "zone:notification-area", "key": "card", "state": "shown", "focus": None,
    "rect": {"x": 400, "y": 10, "w": 300, "h": 120},
    "close": {"x": 676, "y": 10, "w": 24, "h": 24},
    "actions": [{"label": "First", "kind": "callback", "rect": {"x": 410, "y": 90, "w": 130, "h": 30}},
                {"label": "Second", "kind": "callback", "rect": {"x": 550, "y": 90, "w": 130, "h": 30}}],
}]
STATUS["widgets"] = [{"s": "widget:main-status", "rect": {"x": 10, "y": 500, "w": 320, "h": 100},
                      "hover_target": {"x": 290, "y": 500, "w": 40, "h": 32}, "tooltip_visible": False}]
OWNED = dict(started_display=":91", target_display=":91", owned_pid=4242, status_pid=4242,
             url="http://127.0.0.1:5555/mcp")


class RestartSurvivalTests(unittest.TestCase):
    def test_missing_duplicate_and_changed_content_are_distinct(self):
        before = {"first line": "original", "keyed question": [["Choose"]], "widget drawn": True,
                  "safe-mode hotkey": None, "zone assignments": None}
        after = dict(before, **{"first line": "replacement", "keyed question": [["Choose"]] * 2,
                                "widget drawn": False})
        self.assertEqual(g.restart_comparison(before, after), {
            "first line": "changed", "keyed question": "changed", "widget drawn": "absent",
            "safe-mode hotkey": "unmeasured", "zone assignments": "unmeasured",
        })

    def test_adapter_recovery_needs_both_scope_ownership_and_one_original_caption(self):
        status = {"sessions": [{"label": None, "holdings": 0}, {"label": "gesture-restart", "holdings": 3}]}
        surfaces = {"surfaces": [{"s": "portal:g-adapter", "state": "active"},
                                 {"s": "zone:notification-area", "held": True},
                                 {"s": "widget:main-gauge", "held": True}]}
        g.check_adapter_scope(status, surfaces, recovered=True)
        for missing in surfaces["surfaces"]:
            with self.subTest(missing=missing["s"]), self.assertRaises(g.ScenarioFailed):
                g.check_adapter_scope(status, {"surfaces": [s for s in surfaces["surfaces"] if s != missing]},
                                      recovered=True)
        status["sessions"].append({"label": "gesture-restart (2)", "holdings": 0})
        with self.assertRaises(g.ScenarioFailed):
            g.check_adapter_scope(status, surfaces, recovered=True)
        status["sessions"].pop(1)
        status["sessions"][-1]["holdings"] = 3
        with self.assertRaises(g.ScenarioFailed):
            g.check_adapter_scope(status, surfaces, recovered=True)

    def test_adapter_clean_exit_requires_empty_fresh_scope(self):
        status = {"sessions": [{"label": "gesture-restart", "holdings": 0}]}
        surfaces = {"surfaces": [{"s": "widget:main-gauge"}, {"s": "zone:notification-area"}]}
        g.check_adapter_scope(status, surfaces, recovered=False)
        surfaces["surfaces"][0]["held"] = True
        with self.assertRaises(g.ScenarioFailed):
            g.check_adapter_scope(status, surfaces, recovered=False)
        with self.assertRaises(g.ScenarioFailed):
            g.check_adapter_scope({"sessions": []}, {"surfaces": []}, recovered=False)

    def test_placement_tolerance_and_numbered_adapter_label(self):
        status = {"displays": [{"key": "example", "zones": ["subtitle"]}], "unplaced_zones": [],
                  "widgets": [{"s": "widget:dock:test", "session": "gesture-restart (2)"}],
                  "portals": [{"s": "portal:k", "rect": {"x": 5, "y": 4, "w": 320, "h": 240},
                               "output": {"first_visible_line": "k"}}]}
        before = g.restart_observation(status, "k", "dock:progress-bar")
        self.assertTrue(before["widget drawn"])
        status["displays"][0]["key"] = "other"
        for delta, expected in [(1, "same"), (2, "changed")]:
            status["portals"][0]["rect"] = dict(before["portal rect"], x=5 + delta)
            after = g.restart_observation(status, "k", "dock:progress-bar")
            result = g.restart_comparison(before, after)
            self.assertEqual(result["portal rect"], expected)
            self.assertEqual(result["zone assignments"], "changed")
            self.assertNotIn("example", json.dumps(result))


class DockTooltipWitnessTests(unittest.TestCase):
    def test_scope_and_scratch_configuration(self) -> None:
        self.assertNotIn(g.DOCK_TOOLTIP_SCENARIO, g.SCENARIOS)
        self.assertEqual(list(g.EXPLICIT_SCENARIOS), [g.DOCK_TOOLTIP_SCENARIO, g.DOCK_PROGRESS_SCENARIO])
        self.assertEqual(g.OVERLAY_SCENARIOS, ("tray", "go-to-session", "overlay-pointer", "tray-answer", "overlay-shell",
                                               "overlay-topmost-drift"))
        original = g.CONFIG.read_text(encoding="utf-8")
        scratch = tomllib.loads(g.dock_tooltip_config(original))
        self.assertEqual(tomllib.loads(original)["dock"], {"accepts": ["progress-bar", "countdown"]})
        self.assertEqual(scratch["dock"], {"accepts": ["countdown"], "max_rows": 2})
        self.assertEqual(scratch["design_tokens"]["opacity.surface"], "1")
        self.assertEqual(scratch["design_tokens"]["color.surface.container.high"], "#FFD000")
        with self.assertRaises(g.Refused):
            g.dock_tooltip_config(g.dock_tooltip_config(original))

    def test_refuses_missing_binding_mixed_suite_empty_gate_and_nonlinux_before_start(self) -> None:
        scenario = g.DOCK_TOOLTIP_SCENARIO
        identity = ["--expected-dock-build-sha", "a" * 40]
        cases = [
            ("linux", [scenario]),
            ("linux", [*identity, scenario, "portal-reading"]),
            ("linux", [*identity, "--required=", scenario]),
            ("linux", [*identity, "--window-mode", "overlay", scenario]),
            ("linux", [*identity, "--mouse-receipt-diagnostics", scenario]),
            ("linux", identity),
            ("win32", [*identity, scenario]),
        ]
        for platform, args in cases:
            with (self.subTest(platform=platform, args=args), mock.patch.object(g.sys, "platform", platform),
                  mock.patch.object(g.Run, "start") as start, contextlib.redirect_stderr(io.StringIO())):
                with self.assertRaises(SystemExit) as err:
                    g.main(["--exe", "fake-hud", *args])
                self.assertEqual(err.exception.code, 2)
                start.assert_not_called()

    def test_x11_reply_binds_fresh_request_and_live_processes(self) -> None:
        capture = x11.Capture.__new__(x11.Capture)
        capture.seq = 0
        capture.pipe = mock.Mock()
        capture.xvfb = mock.Mock()
        capture.proc = mock.Mock()
        capture.xvfb.poll.return_value = capture.proc.poll.return_value = None
        rect, point = (0, 0, 1, 1), (10, 10)
        reply = {"id": 1, "rect": list(rect), "pointer": list(point), "bytes": 4,
                 "pointer_ns": [101, 102], "acquisition_ns": [103, 104]}
        capture.receive = mock.Mock(return_value=(reply, b"1234"))
        with (mock.patch.object(x11, "send") as send,
              mock.patch.object(x11.time, "monotonic_ns", side_effect=[100, 105])):
            self.assertEqual(capture.sample(rect, point, 120), (reply, b"1234"))
            send.assert_called_once_with(capture.pipe, {"id": 1, "rect": rect, "point": point}, 120)
        capture.receive.return_value = ({**reply, "id": 2}, b"1234")
        with (mock.patch.object(x11, "send"), mock.patch.object(x11.time, "monotonic_ns", return_value=107)):
            with self.assertRaisesRegex(x11.CaptureError, "timestamps"):
                capture.sample(rect, point, 120)
        capture.xvfb.poll.return_value = 1
        with mock.patch.object(x11, "send") as send, self.assertRaisesRegex(x11.CaptureError, "owner"):
            capture.sample(rect, point, 120)
        send.assert_not_called()

    def test_x11_readback_discards_padding_and_requires_complete_rows(self) -> None:
        raw = bytes([3, 2, 1, 0, 9, 8, 7, 6, 123, 45, 67, 89])
        self.assertEqual(x11.bgrx_to_rgba(raw, 2, 1, 12), bytes([1, 2, 3, 255, 7, 8, 9, 255]))
        with self.assertRaises(x11.CaptureError):
            x11.bgrx_to_rgba(raw, 2, 2, 12)
        with self.assertRaises(x11.CaptureError):
            x11.bgrx_to_rgba(raw, 2, 1, 6)

    def test_x11_packet_deadline_and_malformed_length(self) -> None:
        one, two = socket.socketpair()
        with one, two:
            now = time.monotonic_ns()
            x11.send(one, {"id": 1}, now + x11.NS, b"test")
            self.assertEqual(x11.packet(two, now + x11.NS), ({"id": 1}, b"test"))
            with self.assertRaises(TimeoutError):
                x11.packet(two, now)
            one.sendall(x11.HEADER.pack(1, x11.MAX_PIXELS + 1))
            with self.assertRaisesRegex(x11.CaptureError, "packet lengths"):
                x11.packet(two, now + x11.NS)

    def test_early_sample_requires_owned_arrival_clear_pixels_and_distinct_deadline(self) -> None:
        move = (1_000_000_000, 1_030_000_000)
        image = {"pointer_ns": [1_031_000_000, 1_032_000_000],
                 "acquisition_ns": [1_034_000_000, 1_149_000_000], "popup": [True, False]}
        self.assertTrue(g.dock_early_observation(image, move, 1))
        self.assertFalse(g.dock_early_observation(image, move, 0))
        self.assertFalse(g.dock_early_observation({**image, "popup": [True, None]}, move, 1))
        self.assertFalse(g.dock_early_observation({**image, "pointer_ns": [1_029_000_000, 1_032_000_000]}, move, 1))
        self.assertFalse(g.dock_early_observation({**image, "acquisition_ns": [1_034_000_000, 1_151_000_000]}, move, 1))

    def test_joint_read_separates_real_popup_from_single_pixels_or_another_row(self) -> None:
        fill = bytes((*g.DOCK_POPUP_RGB, 255))
        ink = bytes((*g.DOCK_INK_RGB, 255))
        width, height = 80, 48
        frame = (20, 30, width, height)
        pixels = bytearray(b"\x21\x29\x30\xff" * width * height)
        one = (20, 30, width, 24)
        two = (20, 54, width, 24)

        def measure():
            return [g.dock_popup_pixels(g.dock_crop(pixels, frame, roi), width)[0] for roi in (one, two)]

        self.assertEqual(measure(), [False, False])
        pixels[:4] = fill
        self.assertEqual(measure(), [None, False])
        for y in range(26, 45):
            start = 4 * (y * width + 8)
            pixels[start:start + 4 * 64] = fill * 64
        self.assertEqual(measure(), [None, None])
        for y in range(33, 37):
            start = 4 * (y * width + 29)
            pixels[start:start + 4 * 14] = ink * 14
        self.assertEqual(measure(), [None, True])
        verdict, evidence = g.dock_popup_pixels(g.dock_crop(pixels, frame, two), width)
        self.assertIs(verdict, True)
        self.assertEqual(evidence["ink"], 56)
        self.assertEqual(len(evidence["ink_mask_sha256"]), 64)


class PrivateDockClientTests(unittest.TestCase):
    WINDOW = "2097154"

    @staticmethod
    def geometry(width, height):
        return f"WINDOW=2097154\nX=0\nY=0\nWIDTH={width}\nHEIGHT={height}\nSCREEN=0\n"

    def run_fixture(self):
        run = object.__new__(g.Run)
        run.owned_pids = [4242]
        run.xvfb = mock.Mock(pid=3131)
        run.xauthority = Path("/scratch/dock/Xauthority-91")
        run.display = ":91"
        run.dock_build_sha = "a" * 40
        run.guard = mock.Mock()
        run.expect = mock.Mock()
        return run

    def test_fits_only_the_owned_window_before_accepting_status(self):
        run = self.run_fixture()
        replies = [self.WINDOW + "\n", self.geometry(800, 600), "", "", "", self.geometry(1280, 800)]
        outputs = [mock.Mock(stdout=reply) for reply in replies]
        with mock.patch("hud_x11_capture.Capture") as capture, mock.patch.object(
            g.subprocess, "run", side_effect=outputs
        ) as command:
            capture.return_value.close.return_value = {"returncode": 0, "forced": False, "reaped": True}
            run.fit_private_dock_client()

        capture.assert_called_once_with(run.xvfb, run.display, run.xauthority, configure=True)
        capture.return_value.publish_client_geometry.assert_called_once_with(int(self.WINDOW), 4242)
        capture.return_value.close.assert_called_once_with()
        self.assertEqual([call.args[0] for call in command.call_args_list], [
            ["xdotool", "search", "--onlyvisible", "--pid", "4242"],
            ["xdotool", "getwindowgeometry", "--shell", self.WINDOW],
            ["xdotool", "windowsize", "--sync", self.WINDOW, "1280", "800"],
            ["xdotool", "windowmove", "--sync", self.WINDOW, "1", "1"],
            ["xdotool", "windowmove", "--sync", self.WINDOW, "0", "0"],
            ["xdotool", "getwindowgeometry", "--shell", self.WINDOW],
        ])
        self.assertEqual(run.guard.call_count, 1 + len(replies))
        for call in command.call_args_list:
            self.assertEqual(call.kwargs["env"]["DISPLAY"], run.display)
            self.assertEqual(call.kwargs["env"]["XAUTHORITY"], str(run.xauthority))
            self.assertEqual(call.kwargs["timeout"], 2)
        reported = run.expect.call_args.args[1]
        display = {"x": 0, "y": 0, "width": 1280, "height": 800, "primary": True}
        actual = {"pid": 4242, "sha": run.dock_build_sha, "displays": [display]}
        self.assertTrue(reported(actual))
        self.assertFalse(reported({**actual, "pid": 1111}))
        self.assertFalse(reported({**actual, "displays": [{**display, "width": 800}]}))

    def test_ambiguous_client_refuses_before_resize_and_closes_the_probe(self):
        run = self.run_fixture()
        with mock.patch("hud_x11_capture.Capture") as capture, mock.patch.object(
            g.subprocess, "run", return_value=mock.Mock(stdout="2097154\n2097155\n")
        ) as command:
            capture.return_value.close.return_value = {"returncode": 0, "forced": False, "reaped": True}
            with self.assertRaisesRegex(g.Refused, "one visible X11 window"):
                run.fit_private_dock_client()
        command.assert_called_once()
        capture.return_value.publish_client_geometry.assert_not_called()
        capture.return_value.close.assert_called_once_with()
        run.expect.assert_not_called()

    def test_synthetic_geometry_targets_only_the_verified_client(self):
        import hud_x11_capture as x11

        client, root, pid, display = int(self.WINDOW), 1293, 4242, 123
        item = ctypes.c_ulong(pid)
        lib = mock.Mock()
        lib.XInternAtom.return_value = 205

        def property_reply(*args):
            for field, value in zip(args[-5:], (6, 32, 1, 0, ctypes.addressof(item))):
                field._obj.value = value
            return 0

        def geometry_reply(*args):
            for field, value in zip(args[-7:], (root, 0, 0, 1280, 800, 0, 24)):
                field._obj.value = value
            return 1

        lib.XGetWindowProperty.side_effect = property_reply
        lib.XGetGeometry.side_effect = geometry_reply
        lib.XTranslateCoordinates.return_value = 1
        lib.XSendEvent.return_value = 1
        x11.notify_client_geometry(lib, display, root, client, pid)

        sent_display, window, propagate, mask, event = lib.XSendEvent.call_args.args
        self.assertEqual((sent_display, window, propagate, mask), (display, client, 0, 1 << 17))
        configure = event._obj.configure
        self.assertEqual((configure.type, configure.send_event, configure.event, configure.window,
                          configure.x, configure.y, configure.width, configure.height),
                         (22, 1, client, client, 0, 0, 1280, 800))
        lib.XSync.assert_called_once_with(display, 0)
        lib.XSendEvent.reset_mock()
        with self.assertRaisesRegex(x11.CaptureError, "matching client PID"):
            x11.notify_client_geometry(lib, display, root, client, pid + 1)
        lib.XSendEvent.assert_not_called()


class DockProgressWitnessTests(unittest.TestCase):
    def test_config_preserves_the_shipped_theme_and_other_tables(self) -> None:
        original = g.CONFIG.read_text(encoding="utf-8")
        changed = g.dock_progress_config(original)
        scratch = tomllib.loads(changed)
        shipped = tomllib.loads(original)
        self.assertEqual(scratch.pop("dock"), {"accepts": ["progress-bar"], "max_rows": 2})
        self.assertEqual(shipped.pop("dock"), {"accepts": ["progress-bar", "countdown"]})
        self.assertEqual(scratch, shipped)
        self.assertNotIn(g.DOCK_PROGRESS_SCENARIO, g.SCENARIOS)
        with self.assertRaises(g.Refused):
            g.dock_progress_config(changed)

    def test_requires_explicit_linux_binding_and_dispatches_only_the_selected_witness(self) -> None:
        progress, tooltip = g.DOCK_PROGRESS_SCENARIO, g.DOCK_TOOLTIP_SCENARIO
        identity = ["--expected-dock-build-sha", "c" * 40]
        cases = [
            ("linux", [progress]),
            ("linux", [*identity, progress, tooltip]),
            ("linux", [*identity, "--required", tooltip, progress]),
            ("linux", [*identity, "--required=", progress]),
            ("linux", [*identity, "--injector", "sendinput", progress]),
            ("linux", [*identity, "--window-mode", "overlay", progress]),
            ("linux", [*identity, "--mouse-receipt-diagnostics", progress]),
            ("win32", [*identity, "--injector", "xtest", progress]),
        ]
        for platform, args in cases:
            with (self.subTest(platform=platform, args=args), mock.patch.object(g.sys, "platform", platform),
                  mock.patch.object(g.Run, "start") as start, contextlib.redirect_stderr(io.StringIO())):
                with self.assertRaises(SystemExit) as err:
                    g.main(["--exe", "fake-hud", *args])
                self.assertEqual(err.exception.code, 2)
                start.assert_not_called()

        for name in (progress, tooltip):
            with (self.subTest(name=name), tempfile.TemporaryDirectory() as temp,
                  mock.patch.object(g.sys, "platform", "linux"), mock.patch.object(g, "WINDOWS", False),
                  mock.patch.object(g, "git_sha", return_value="c" * 12), mock.patch.object(g.Run, "start"),
                  mock.patch.object(g.Run, "status", return_value={}),
                  mock.patch.object(g, "run_scenarios", return_value=[{"scenario": name, "outcome": "PASS", "seconds": 0.1}]) as play,
                  contextlib.redirect_stdout(io.StringIO())):
                out = Path(temp) / "absent"
                argv = ["--exe", "fake-hud", "--out", str(out), *identity, name]
                self.assertEqual(g.main(argv), 0)
                run, selected = play.call_args.args
                self.assertEqual(selected, [name])
                self.assertEqual((run.dock_scenario, run.dock_build_sha), (name, "c" * 40))
                self.assertEqual(json.loads((out / "verdict.json").read_text())["required"], [name])

    def test_tint_requires_paired_rgb_direction(self) -> None:
        dark = bytes([22, 26, 32, 255])
        bright = bytes([36, 40, 45, 255])
        red_only = bytes([45, 26, 32, 255])
        alpha_only = bytes([22, 26, 32, 240])
        self.assertEqual(g.dock_progress_tint(dark * 4, bright + red_only + alpha_only + dark), (1, 4))
        self.assertEqual(g.dock_progress_tint(dark * 4, bright * 4), (4, 4))
        with self.assertRaises(ValueError):
            g.dock_progress_tint(dark, bright[:3])

    def test_real_scenario_oracles_with_mocked_native_and_transport_boundaries(self) -> None:
        screen = (400, 300)
        fit = g.dock_progress_fit_scale(screen[0])
        frame = (50, 60, 128, 48)
        blank, card, tint = (bytes(rgb) for rgb in ([63, 63, 89, 255], [22, 26, 32, 255], [39, 43, 49, 255]))
        background = blank * 128 * 8
        baseline = card * 128 * 20 + background + card * 128 * 20
        hovered = tint * 128 * 20 + background + card * 128 * 20
        removed = blank * 128 * 20 + background + card * 128 * 20
        sha = "c" * 40

        def status(rows, *, lit=False, b_identity="widget:b", scale=fit):
            b = {"session": "dock-progress-b", "s": b_identity, "display": 0,
                 "rect": {"x": 50, "y": 88, "w": 128, "h": 20}, "tooltip_visible": False}
            a = {"session": "dock-progress-a", "s": "widget:a", "display": 0,
                 "rect": {"x": 50, "y": 60, "w": 128, "h": 20}, "tooltip_visible": lit}
            return {"pid": 4242, "sha": sha, "displays": [{"primary": True, "x": 0, "y": 0,
                    "width": screen[0], "height": screen[1]}], "window_activations": 0,
                    "dock": {"rows": rows, "capacity": 2, "overflow": [], "scale": scale, "roster": {"mode": "collapsed"}},
                    "widgets": {0: [], 1: [b], 2: [a, b]}[rows]}

        faults = {
            "pass": None,
            "wrong_fit": "measured fit",
            "early": "early sample was late or changed",
            "premature": "changed before its authored dwell",
            "peer_pixels": "changed the peer B card pixels",
            "short_a_ttl": "natural expiry could overlap",
            "short_b_ttl": "natural expiry could overlap",
            "slow_delete": "DELETE did not complete within one second",
            "peer_identity": "preserve B's exact drawn identity",
        }
        for fault, expected_failure in faults.items():
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as temp:
                out = Path(temp)
                run = mock.Mock()
                run.out, run.pid, run.dock_build_sha, run.display = out, 4242, sha, ":91"
                run.exe = out / "fake-hud"
                run.exe.write_bytes(b"pure synthetic binary identity")
                binary_hash = hashlib.sha256(run.exe.read_bytes()).hexdigest()
                run.hud.poll.return_value = None
                run.settle.side_effect = [status(0, scale=1.0 if fault == "wrong_fit" else fit), status(2)]
                run.status.side_effect = [status(2, lit=True),
                                          status(1, b_identity="widget:new" if fault == "peer_identity" else "widget:b")]
                run.inj.calls = 2
                clock = 1_000_000_000
                motion = 0

                def monotonic_ns():
                    nonlocal clock
                    clock += 1_000_000
                    return clock

                def move(x, y):
                    nonlocal motion
                    if (x, y) != (10, 10):
                        motion = clock

                def release_a():
                    nonlocal clock
                    if fault == "slow_delete":
                        clock += x11.NS
                    return 202

                run.glide.side_effect = move
                a, b = mock.Mock(session="temporary-auth-a"), mock.Mock(session="temporary-auth-b")
                a.call.return_value = False, {"ok": True,
                                              "expires_in_ms": 1000 if fault == "short_a_ttl" else 60_000}
                b.call.return_value = False, {"ok": True,
                                              "expires_in_ms": 1000 if fault == "short_b_ttl" else 60_000}
                a.end.side_effect = release_a
                b.end.return_value = 202
                capture = mock.Mock(ready={"peer": {"pid": 2479}, "root": 3})
                capture.close.return_value = {"returncode": 0, "forced": False, "reaped": True}
                images = iter(("blank", "baseline", "early", "due", "released"))

                def sample(rect, point, _deadline):
                    nonlocal clock
                    phase = next(images)
                    points = {"blank": (10, 10), "baseline": (10, 10)}
                    self.assertEqual(point, points.get(phase, (114, 70)))
                    self.assertEqual(rect, (0, 0, *screen) if phase == "blank" else frame)
                    if phase == "due":
                        clock = motion + (160_000_000 if fault == "premature" else 220_000_000)
                    pixels = {"blank": blank * screen[0] * screen[1], "baseline": baseline,
                              "early": hovered if fault == "early" else baseline,
                              "due": hovered[:-4] + tint if fault == "peer_pixels" else hovered,
                              "released": removed}[phase]
                    pointer_at = monotonic_ns()
                    return {"pointer_ns": [pointer_at, pointer_at + 10],
                            "acquisition_ns": [pointer_at + 20, pointer_at + 30]}, pixels

                capture.sample.side_effect = sample
                with (mock.patch.object(g, "SCREEN", screen), mock.patch.object(g.time, "monotonic_ns", monotonic_ns),
                      mock.patch.object(g, "dock_build_evidence", return_value={"exe_sha256": binary_hash}),
                      mock.patch.object(g, "SessionSmoke", side_effect=[a, b]),
                      mock.patch.object(x11, "Capture", return_value=capture)):
                    if expected_failure is None:
                        g.scenario_dock_progress_hover(run)
                        self.assertEqual(run.glide.call_args_list, [mock.call(10, 10), mock.call(114, 70)])
                    else:
                        with self.assertRaisesRegex(g.ScenarioFailed, expected_failure):
                            g.scenario_dock_progress_hover(run)
                if fault == "wrong_fit":
                    a.end.assert_not_called()
                    b.end.assert_not_called()
                    capture.close.assert_not_called()
                else:
                    a.end.assert_called_once_with()
                    b.end.assert_called_once_with()
                    capture.close.assert_called_once_with()
                raw = (out / f"{g.DOCK_PROGRESS_SCENARIO}.json").read_text()
                self.assertNotIn("temporary-auth", raw)
                self.assertNotIn("widget:b", raw)
                report = json.loads(raw)
                self.assertEqual(report["verdict"], "PASS" if expected_failure is None else "FAIL")
                if expected_failure is None:
                    self.assertTrue(report["same_b_instance_and_rect"])
                    self.assertEqual(report["cleanup"]["sessions"], [202, 202])
                    self.assertIn("a-exit", report["images"])
                    self.assertLess(report["exit_deadline_ns"], report["earliest_expiry_bound_ns"])
                if fault in {"short_a_ttl", "short_b_ttl"}:
                    self.assertNotIn("a_delete", report)
                    self.assertNotIn("a-exit", report["images"])
                    self.assertGreaterEqual(report["exit_deadline_ns"], report["earliest_expiry_bound_ns"])


class WindowsDockProgressWitnessTests(unittest.TestCase):
    def test_windows_explicit_route_and_host_refusal(self) -> None:
        name, sha = g.DOCK_PROGRESS_SCENARIO, "b" * 40
        binding = ["--expected-dock-build-sha", sha]
        with (mock.patch.object(g, "WINDOWS", True), mock.patch.object(g.sys, "platform", "win32"),
              mock.patch.object(g, "WIN", mock.Mock()), mock.patch.object(g.Run, "start") as start,
              contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO())):
            for flags in ([name], [*binding, "--required=", name], [*binding, name, "portal-reading"],
                          [*binding, "--window-mode", "overlay", name], [*binding, g.DOCK_TOOLTIP_SCENARIO],
                          [*binding, "--mouse-receipt-diagnostics", name]):
                with self.subTest(flags=flags), self.assertRaises(SystemExit) as error:
                    g.main(["--exe", "fake", *flags])
                self.assertEqual(error.exception.code, 2)
            start.assert_not_called()
            with (tempfile.TemporaryDirectory() as tmp, mock.patch.object(g, "git_sha", return_value=sha[:12]),
                  mock.patch.object(
                      g.Run,
                      "status",
                      return_value={
                          "pid": 4242,
                          "owner_away": {"away": False, "locked": False, "remote": False, "display": "on"},
                      },
                  ),
                  mock.patch.object(g, "scenario_windows_dock_progress_hover") as proof):
                out = Path(tmp) / "absent"
                g.WIN.screen_size.return_value = (1024, 768)
                self.assertEqual(g.main(["--exe", "fake", "--out", str(out), *binding, name]), 0)
                selected = proof.call_args.args[0]
                self.assertEqual((selected.injector, selected.dock_scenario, selected.dock_build_sha),
                                 ("sendinput", name, sha))
                timeline = json.loads((out / "timeline.json").read_text())
                self.assertEqual(timeline["screen"], [1024, 768])
                self.assertEqual([(item["scenario"], item["outcome"]) for item in timeline["results"]], [(name, "PASS")])
        with (mock.patch.object(g, "WINDOWS", True),
              mock.patch.dict(g.os.environ, {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "self-hosted"}),
              mock.patch.object(g.tempfile, "mkdtemp") as scratch):
            run = g.Run(Path("unused"), Path("unused"), injector="sendinput", dock_build_sha=sha, dock_scenario=name)
            with self.assertRaisesRegex(g.Refused, "GitHub-hosted"):
                run.start()
            scratch.assert_not_called()

    def test_windows_progress_teardown_leaves_unowned_process_alone(self) -> None:
        run = g.Run(Path("unused"), Path("unused"), injector="sendinput", dock_build_sha="c" * 40)
        run.hud = mock.Mock()
        run.hud.poll.return_value = 0
        run.owned_pids = [4242]
        with (mock.patch.object(run, "_strays", return_value=[2525]),
              mock.patch.object(g, "kill_pid") as kill, mock.patch.object(g, "pid_alive") as pid_alive):
            self.assertEqual(run.stop(), ["unexpected unowned HUD"])
            kill.assert_not_called()
            pid_alive.assert_not_called()

    def test_dock_progress_fit_scale_matches_shipped_tokens(self) -> None:
        widest_row = 136 + 8 + 52 * (320 / 50)
        self.assertAlmostEqual(g.dock_progress_fit_scale(1024), (0.35 * 1024) / widest_row, places=9)
        self.assertAlmostEqual(g.dock_progress_fit_scale(1280), (0.35 * 1280) / widest_row, places=9)
        self.assertEqual(g.dock_progress_fit_scale(1920), 1.0)

    def test_windows_progress_requires_native_ownership_and_independent_live_state(self) -> None:
        sha = "c" * 40
        owner = {"pid": 4242, "hwnd": 111}
        screen = (1024, 768)
        outside, inside = (10, 10), (284, 111)
        fit = g.dock_progress_fit_scale(screen[0])

        def status(rows, *, a_active=False, b_active=False, peer="widget:b", present=2):
            a = {"session": "dock-progress-a", "s": "widget:a", "display": 0,
                 "rect": {"x": 159, "y": 92, "w": 250, "h": 39}, "tooltip_visible": a_active}
            b = {"session": "dock-progress-b", "s": peer, "display": 0,
                 "rect": {"x": 159, "y": 137, "w": 250, "h": 39}, "tooltip_visible": b_active}
            return {"pid": 4242, "sha": sha, "displays": [{"primary": True, "x": 0, "y": 0,
                    "width": 1024, "height": 768}], "window_activations": 0, "frames_presented": present,
                    "dock": {"rows": rows, "capacity": 2, "overflow": [], "scale": fit},
                    "widgets": {0: [], 1: [b], 2: [a, b]}[rows]}

        faults = {
            "pass": None,
            "wrong_build": "PID, build or display changed",
            "wrong_geometry": "PID, build or display changed",
            "wrong_fit": "measured capacity and fit",
            "stale_96dp_fit": "measured capacity and fit",
            "foreign_point": "before SendInput",
            "lost_point_after_send": "before cursor arrival|verified physical cursor arrival",
            "zero_move": "submitted once in full",
            "shared_scope": "shared a scope",
            "shared_instance": "independently scoped",
            "peer_lit": "changed B",
            "no_presentation": "never presented an A-only hover",
            "short_ttl": "natural expiry could overlap",
            "late_delete": "DELETE in one second",
            "replaced_peer": "changed the peer or cursor",
            "no_exit_presentation": "exit left A drawn",
        }
        for fault, failure in faults.items():
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp)
                run = mock.Mock(pid=4242, dock_build_sha=sha, out=out, exe=out / "fake.exe")
                run.exe.write_bytes(b"fake exact executable")
                run.hud.poll.return_value = None
                run.inj.calls = []
                win = mock.Mock()
                win.screen_size.return_value, win.fullscreen_window.return_value = screen, owner["hwnd"]
                win.system_dpi.return_value, win.foreground_identity.return_value = 96, owner
                win.cursor_position.return_value = outside
                win.window_at.side_effect = lambda p: None if p == inside and (fault == "foreign_point" or (
                    fault == "lost_point_after_send" and len(run.inj.calls) == 2)) else owner
                a = mock.Mock(session="private-a")
                b = mock.Mock(session=a.session if fault == "shared_scope" else "private-b")
                for session in (a, b):
                    session.call.return_value = False, {"ok": True, "expires_in_ms": 1000 if fault == "short_ttl" else 60_000}
                    session.end.return_value = 202
                empty = status(0)
                if fault == "wrong_build":
                    empty["sha"] = "d" * 40
                if fault == "wrong_geometry":
                    empty["displays"][0]["width"] = 1280
                if fault == "wrong_fit":
                    empty["dock"]["scale"] = 1.0
                if fault == "stale_96dp_fit":
                    empty["dock"]["scale"] = 0.35 * screen[0] / (96 + 8 + 52 * 6.4)
                run.settle.side_effect = [empty, status(2, peer="widget:a" if fault == "shared_instance" else "widget:b")]
                hover = status(2, a_active=True, b_active=fault == "peer_lit", present=2 if fault == "no_presentation" else 3)
                released = status(1, peer="widget:new-b" if fault == "replaced_peer" else "widget:b",
                                  present=3 if fault == "no_exit_presentation" else 4)
                observed = [hover, released]
                if fault == "no_exit_presentation":
                    observed += [released] * 100
                run.status.side_effect = None if fault == "no_presentation" else observed
                run.status.return_value = hover
                clock = 10_000_000_000

                def advance(seconds):
                    nonlocal clock
                    clock += int(seconds * 1_000_000_000)

                def move(x, y, *, before_send):
                    before_send()
                    run.inj.calls.append({"what": f"move {x},{y}", "requested": 1,
                                          "sent": 0 if fault == "zero_move" else 1})
                    win.cursor_position.return_value = (x, y)
                    advance(0.01)

                def release():
                    if fault == "late_delete":
                        advance(1.001)
                    return 202

                run.inj.move_abs.side_effect = move
                a.end.side_effect = release
                with (mock.patch.object(g, "WIN", win), mock.patch.object(g, "SessionSmoke", side_effect=[a, b]),
                      mock.patch.object(g.time, "monotonic_ns", side_effect=lambda: clock),
                      mock.patch.object(g.time, "sleep", side_effect=advance)):
                    if failure is None:
                        g.scenario_windows_dock_progress_hover(run)
                    else:
                        with self.assertRaisesRegex(g.ScenarioFailed, failure):
                            g.scenario_windows_dock_progress_hover(run)
                raw = (out / f"{g.DOCK_PROGRESS_SCENARIO}.json").read_text()
                self.assertNotIn("private-a", raw)
                self.assertNotIn("widget:b", raw)
                report = json.loads(raw)
                self.assertEqual(report["verdict"], "FAIL" if failure else "PASS")
                if failure is None:
                    self.assertAlmostEqual(report["dock_scale"], 0.35 * 1024 / (136 + 8 + 52 * 6.4), places=9)
                    self.assertEqual([entry["point"] for entry in report["moves"]], [list(outside), list(inside)])
                    self.assertEqual(report["hover_flags"], [True, False])
                    self.assertEqual(report["deletes"], [202, 202])
                    self.assertEqual((report["hover_presented"], report["exit_presented"]), (3, 4))
                    self.assertLess(report["exit_deadline_ns"], report["earliest_expiry_bound_ns"])
                    self.assertTrue(report["same_b_instance_and_rect"])
                if fault in {"short_ttl", "no_presentation"}:
                    self.assertNotIn("a_delete", report)
                if fault == "foreign_point":
                    self.assertEqual(len(run.inj.calls), 1)


class GuardTests(unittest.TestCase):
    def test_optional_mouse_receipts_bind_identity_and_report_incomplete_capture_without_raising(self) -> None:
        for case in ("captured", "empty", "no-startup", "rotation", "identity", "survivor", "restart", "read-error",
                     "prepare-error", "receipt-error", "oversized", "unparsed", "truncated", "contained-scratch"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp)
                exe = out / "tze_hud.exe"
                exe.write_bytes(b"owned test executable")
                capture = g.MouseReceiptCapture(out)
                env = {"TZE_HUD_LOG": "info", "TZE_HUD_LOG_JSON": "1"}
                prepare_error = (mock.patch.object(g.hashlib, "file_digest", side_effect=OSError("unreadable"))
                                 if case == "prepare-error" else contextlib.nullcontext())
                if case == "contained-scratch":
                    (out / "raw").mkdir()
                scratch = (mock.patch.object(g.tempfile, "mkdtemp", return_value=str(out / "raw"))
                           if case == "contained-scratch" else contextlib.nullcontext())
                with mock.patch.object(g.subprocess, "run", return_value=mock.Mock(stdout="a" * 40)), prepare_error, scratch:
                    capture.prepare(env, exe)
                self.assertEqual(env["TZE_HUD_LOG"], "info")
                self.assertEqual(env["TZE_HUD_LOG_JSON"], "1")
                if case in ("prepare-error", "contained-scratch"):
                    self.assertNotIn("TZE_HUD_FILE_LOG", env)
                else:
                    self.assertEqual(env["TZE_HUD_FILE_LOG"], "info,tze_hud_runtime::windowed=debug")
                    self.assertFalse(capture.directory.is_relative_to(out))
                    self.assertEqual(Path(env["TZE_HUD_LOG_DIR"]), capture.directory)
                    (capture.directory / "hud-diag.log").write_bytes(b"UNRELATED_PANIC_PAYLOAD\n")
                    if case != "empty":
                        log = capture.directory / "tze_hud.log"
                        mouse = (b"2026-11-27T12:00:00.123456Z DEBUG tze_hud_runtime::windowed: "
                                 b"main thread: mouse input state=Pressed button=Left secondary=None x=42.0 y=-1.5\n"
                                 b"2026-11-27T12:00:00.124456Z DEBUG tze_hud_runtime::windowed: "
                                 b"main thread: mouse input state=Released button=Left secondary=Some(1) x=42.0 y=-1.5\n")
                        log.write_bytes((b"" if case == "no-startup" else b"INFO log file path=owned\n")
                                        + b"INFO UNRELATED_INFO_PAYLOAD\n" + mouse * (5_001 if case == "truncated" else 1))
                        if case == "rotation":
                            (capture.directory / "tze_hud.log.1").write_bytes(b"older history\n")
                        elif case == "oversized":
                            with log.open("ab") as raw:
                                raw.truncate(13 * 1024 * 1024)
                        elif case == "unparsed":
                            with log.open("ab") as raw:
                                raw.write(b"main thread: mouse input UNPARSED_PAYLOAD\n")
                capture.observe({"pid": 4242, "sha": "b" * 40 if case == "identity" else "a" * 40}, 4242)
                owned = [4242]
                if case == "restart":
                    capture.end_interval()
                    self.assertIn("until", capture.evidence["identities"][0])
                    owned.append(4243)
                    capture.observe({"pid": 4243, "sha": "a" * 40}, 4243)
                read_error = (mock.patch.object(Path, "open", side_effect=OSError("capture unavailable"))
                              if case == "read-error" else contextlib.nullcontext())
                receipt_error = (mock.patch.object(Path, "write_text", side_effect=OSError("receipt unavailable"))
                                 if case == "receipt-error" else contextlib.nullcontext())
                with read_error, receipt_error:
                    receipt = capture.finish(owned, ["hud pid 4242"] if case == "survivor" else [])
                expected = ("captured" if case == "captured" else
                            "unavailable" if case in ("empty", "prepare-error", "read-error", "oversized", "contained-scratch")
                            else "partial")
                self.assertEqual(receipt["capture_status"], expected)
                self.assertTrue(receipt["absence_is_inconclusive"])
                self.assertEqual(receipt["owned_pids"], owned)
                if case == "captured":
                    self.assertEqual(receipt["mouse_records"], 2)
                    self.assertEqual(receipt["exe_sha256"], hashlib.sha256(exe.read_bytes()).hexdigest())
                    self.assertTrue(receipt["identities"][0]["matches"])
                    records = [json.loads(line) for line in (out / "mouse-receipts.jsonl").read_text().splitlines()]
                    self.assertEqual([r["state"] for r in records], ["Pressed", "Released"])
                    self.assertEqual([r["secondary"] for r in records], ["None", "Some(1)"])
                    self.assertEqual(records[0]["timestamp"], "2026-11-27T12:00:00.123456Z")
                    self.assertEqual((records[0]["button"], records[0]["x"], records[0]["y"]), ("Left", "42.0", "-1.5"))
                    self.assertEqual(receipt["source_files"][0]["mouse_records"], 2)
                if case == "truncated":
                    self.assertTrue(receipt["projection_truncated"])
                    self.assertEqual(receipt["projected_mouse_records"], 10_000)
                if capture.directory:
                    self.assertEqual(capture.directory.exists(), case == "survivor")
                    if case == "survivor":
                        g.shutil.rmtree(capture.directory)
                for artifact in out.iterdir():
                    data = artifact.read_bytes()
                    for excluded in (b"UNRELATED_PANIC_PAYLOAD", b"UNRELATED_INFO_PAYLOAD", b"UNPARSED_PAYLOAD"):
                        self.assertNotIn(excluded, data)
                self.assertFalse((out / "tze_hud.log").exists())
                self.assertFalse((out / "hud-diag.log").exists())
                if case.endswith("error"):
                    self.assertTrue(receipt["errors"])

    def test_only_the_resident_witness_enables_grpc_and_it_requires_the_owned_pid(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            workspace = Path(tmp)
            for witness, reported_pid, diagnostics in ((False, 4242, False), (True, 4242, False),
                                                       (True, 999, False), (False, 4242, True)):
                with self.subTest(witness=witness, reported_pid=reported_pid, diagnostics=diagnostics):
                    run = g.Run(exe=Path("tze_hud"), out=workspace)
                    if diagnostics:
                        run.mouse_receipts = g.MouseReceiptCapture(workspace)
                    home = workspace / f"home-{witness}-{reported_pid}-{diagnostics}"
                    home.mkdir()
                    xvfb = mock.Mock(**{"poll.return_value": None})
                    hud = mock.Mock(pid=4242, **{"poll.return_value": None})
                    config = workspace / "tze_hud.toml"
                    with mock.patch.object(g.tempfile, "mkdtemp", return_value=str(home)), \
                            mock.patch.object(g, "start_xvfb", return_value=(xvfb, ":91")), \
                            mock.patch.object(g, "seed_config", return_value=config), \
                            mock.patch.object(g.subprocess, "Popen", return_value=hud) as spawn, \
                            mock.patch.object(g, "wait_for_mcp"), \
                            mock.patch.object(g, "XTest") as injector, \
                            mock.patch.object(g.MouseReceiptCapture, "prepare") as prepare, \
                            mock.patch.object(g.Run, "guard"), \
                            mock.patch.object(g.Run, "status", return_value={"pid": reported_pid}):
                        if reported_pid != hud.pid:
                            with self.assertRaises(g.Refused):
                                run.start(resident_raster=witness)
                        else:
                            run.start(resident_raster=witness)
                        command = spawn.call_args.args[0]
                        self.assertEqual(prepare.call_count, int(diagnostics))
                        if diagnostics:
                            self.assertIs(prepare.call_args.args[0], spawn.call_args.kwargs["env"])
                            self.assertEqual(prepare.call_args.args[1], run.exe)
                        grpc_port = int(command[command.index("--grpc-port") + 1])
                        mcp_port = int(command[command.index("--mcp-port") + 1])
                        self.assertGreater(mcp_port, 0)
                        if witness:
                            self.assertGreater(grpc_port, 0)
                            self.assertNotEqual(mcp_port, grpc_port)
                            injector.assert_not_called()
                        else:
                            self.assertEqual(grpc_port, 0)
                            injector.assert_called_once()

    def test_owned_display_pid_and_loopback_pass(self) -> None:
        g.check_owned(**OWNED)

    def test_wrong_display_refuses(self) -> None:
        for target in (":0", None, ""):
            with self.subTest(target=target), self.assertRaisesRegex(g.Refused, "not the Xvfb"):
                g.check_owned(**{**OWNED, "target_display": target})
        with self.assertRaisesRegex(g.Refused, "not the Xvfb"):
            g.check_owned(**{**OWNED, "started_display": None, "target_display": None})

    def test_borrowed_url_refuses(self) -> None:
        with self.assertRaisesRegex(g.Refused, "borrowed"):
            g.check_owned(**{**OWNED, "url": "http://192.0.2.7:9090/mcp"})

    def test_missing_owned_pid_refuses(self) -> None:
        with self.assertRaisesRegex(g.Refused, "no owned HUD"):
            g.check_owned(**{**OWNED, "owned_pid": None})

    def test_foreign_status_pid_refuses(self) -> None:
        # Another HUD answering on the port (borrowed or a stale instance).
        with self.assertRaisesRegex(g.Refused, "not the owned HUD"):
            g.check_owned(**{**OWNED, "status_pid": 999})

    def test_injector_refuses_before_running_xdotool(self) -> None:
        def refuse() -> None:
            raise g.Refused("guard says no")

        injector = g.XTest(":91", refuse)
        injector._unicode_keycodes["é"] = 97
        with mock.patch.object(g.subprocess, "run") as run:
            for act in (lambda: injector.move_abs(1, 2), lambda: injector.click(), lambda: injector.key("Tab"),
                        lambda: injector.key_state("shift", True), lambda: injector.type("x"),
                        lambda: injector.type_unicode("é"), lambda: injector.type_unicode(""),
                        lambda: injector.restore_unicode_keymap(), lambda: injector.button(True)):
                with self.assertRaises(g.Refused):
                    act()
            run.assert_not_called()

    def test_injector_targets_only_its_display(self) -> None:
        injector = g.XTest(":91", lambda: None)
        with mock.patch.object(g.subprocess, "run") as run:
            injector.click()
        self.assertEqual(run.call_args.kwargs["env"]["DISPLAY"], ":91")

    def test_type_unicode_maps_distinct_unused_keycodes_and_reuses_them(self) -> None:
        pke = "\n".join([
            "keycode   8 =",
            "keycode   9 = Escape NoSymbol Escape",
            "keycode  97 =",
            "keycode 103 = NoSymbol NoSymbol",
            "keycode 120 =",
            "keycode 132 =",
            "keycode 149 =",
        ]) + "\n"
        guards = 0

        def guard() -> None:
            nonlocal guards
            guards += 1

        injector = g.XTest(":91", guard)
        calls: list[tuple[list[str], str | None, str]] = []

        def fake_run(cmd, **kwargs):
            calls.append((list(cmd), kwargs.get("input"), kwargs["env"]["DISPLAY"]))
            stdout = pke if cmd == ["xmodmap", "-pke"] else ""
            return g.subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

        with mock.patch.object(g.subprocess, "run", side_effect=fake_run):
            injector.type_unicode("héllo ✓ 你好🚀é")
            # Reusing already-mapped characters does not touch xmodmap again.
            injector.type_unicode("é你好")
            injector.restore_unicode_keymap()
            injector.restore_unicode_keymap()  # No-op once restored.

        self.assertEqual([cmd for cmd, _, _ in calls], [
            ["xmodmap", "-pke"],
            ["xmodmap", "-"],
            ["xdotool", "type", "--delay", "30", "--", "héllo ✓ 你好🚀é"],
            ["xdotool", "type", "--delay", "30", "--", "é你好"],
            ["xmodmap", "-"],
        ])
        self.assertTrue(all(display == ":91" for _, _, display in calls))
        self.assertEqual(calls[1][1], (
            "keycode 97 = U00E9 U00E9\n"
            "keycode 103 = U2713 U2713\n"
            "keycode 120 = U4F60 U4F60\n"
            "keycode 132 = U597D U597D\n"
            "keycode 149 = U1F680 U1F680\n"
        ))
        self.assertEqual(calls[4][1], (
            "keycode 97 =\n"
            "keycode 103 =\n"
            "keycode 120 =\n"
            "keycode 132 =\n"
            "keycode 149 =\n"
        ))
        self.assertEqual(guards, 5)
        self.assertEqual(injector.calls, 2)

    def test_type_unicode_ascii_and_empty_skip_xmodmap(self) -> None:
        guards = 0

        def guard() -> None:
            nonlocal guards
            guards += 1

        injector = g.XTest(":91", guard)
        with mock.patch.object(g.subprocess, "run") as run:
            injector.type_unicode("")
            injector.type_unicode("-plain ascii!")
        self.assertEqual(guards, 2)
        run.assert_called_once()
        self.assertEqual(run.call_args.args[0], ["xdotool", "type", "--delay", "30", "--", "-plain ascii!"])

    def test_type_unicode_error_paths_do_not_corrupt_state(self) -> None:
        injector = g.XTest(":91", lambda: None)
        pke_short = "keycode   8 =\nkeycode  97 =\n"
        with mock.patch.object(
            g.subprocess,
            "run",
            return_value=g.subprocess.CompletedProcess(["xmodmap", "-pke"], 0, stdout=pke_short, stderr=""),
        ) as run:
            with self.assertRaisesRegex(RuntimeError, "not enough unused X11 keycodes"):
                injector.type_unicode("é✓")
        run.assert_called_once()
        self.assertEqual(injector._unicode_keycodes, {})

        def fail_apply(cmd, **kwargs):
            if cmd == ["xmodmap", "-pke"]:
                return g.subprocess.CompletedProcess(cmd, 0, stdout="keycode 97 =\nkeycode 103 =\n", stderr="")
            raise g.subprocess.CalledProcessError(1, cmd, stderr="xmodmap failed")

        with mock.patch.object(g.subprocess, "run", side_effect=fail_apply) as run:
            with self.assertRaises(g.subprocess.CalledProcessError):
                injector.type_unicode("é✓")
        self.assertEqual([c.args[0] for c in run.call_args_list], [["xmodmap", "-pke"], ["xmodmap", "-"]])
        self.assertEqual(injector._unicode_keycodes, {})
        self.assertEqual(injector.calls, 0)

    def test_dead_xvfb_refuses_before_reading_status(self) -> None:
        run = g.Run(exe=Path("tze_hud"), out=Path("."), display=":91")
        run.xvfb = mock.Mock(**{"poll.return_value": 0})
        with mock.patch.object(g.Run, "status") as status, self.assertRaisesRegex(g.Refused, "Xvfb is gone"):
            run.guard()
        status.assert_not_called()


WIN_OWNED = dict(github_actions="true", foreground_pid=4242, owned_hud_pid=4242, helper_pids=[77],
                 status_pid=4242, url="http://127.0.0.1:5555/mcp")


def native_input_boundary():
    """Load the real Win32 boundary with inert DLL handles on either host OS."""
    spec = importlib.util.spec_from_file_location("test_sendinput_boundary", Path(__file__).with_name("hud_sendinput.py"))
    native = importlib.util.module_from_spec(spec)
    with mock.patch.object(ctypes, "WinDLL", create=True):
        spec.loader.exec_module(native)
    return native


class WindowsGuardTests(unittest.TestCase):
    def test_desktop_capture_keeps_pointer_sized_handles_and_releases_resources(self) -> None:
        native = native_input_boundary()
        screen, memory, bitmap, previous = (0x123456780 + n for n in range(4))
        native.screen_size = lambda: (2, 1)
        native.user32.GetDC.return_value = screen
        native.gdi32.CreateCompatibleDC.return_value = memory
        native.gdi32.CreateCompatibleBitmap.return_value = bitmap
        calls = []

        def blit(dst, _x, _y, _w, _h, src, _sx, _sy, _rop):
            calls.append(("blit", dst, src))
            return 1

        def read(dc, image, _start, rows, data, _header, _usage):
            calls.append(("read", dc, image))
            ctypes.memmove(data, b"\x03\x02\x01\x00" * 2, 8)
            return rows

        # Call genuine ctypes C boundaries through the declarations installed by
        # the module. An undeclared API truncates these handles to a C int.
        signatures = {
            "BitBlt": [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
                       ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_uint32],
            "GetDIBits": [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint32,
                          ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint32],
        }
        callbacks = []
        for name, callback in (("BitBlt", blit), ("GetDIBits", read)):
            actual = ctypes.CFUNCTYPE(ctypes.c_int, *signatures[name])(callback)
            callbacks.append(actual)  # Keep the C callback alive through capture.
            boundary = ctypes.CFUNCTYPE(ctypes.c_int)(ctypes.cast(actual, ctypes.c_void_p).value)
            declaration = getattr(native.gdi32, name).__dict__.get("argtypes")
            if declaration is not None:
                boundary.argtypes = declaration
            setattr(native.gdi32, name, boundary)

        for failure in (None, "blit", "read"):
            with self.subTest(failure=failure):
                calls.clear()
                for api in (native.gdi32.DeleteDC, native.gdi32.DeleteObject, native.user32.ReleaseDC):
                    api.reset_mock()
                native.gdi32.SelectObject.reset_mock()

                def select(dc, image):
                    calls.append(("select", dc, image))
                    return previous if image == bitmap else bitmap

                native.gdi32.SelectObject.side_effect = select
                if failure:
                    api = "BitBlt" if failure == "blit" else "GetDIBits"
                    with mock.patch.object(native.gdi32, api, return_value=0), self.assertRaises(OSError):
                        native.desktop_rgba()
                else:
                    self.assertEqual(native.desktop_rgba(), (2, 1, b"\x01\x02\x03\xff" * 2))
                    self.assertEqual(calls, [("select", memory, bitmap), ("blit", memory, screen),
                                             ("select", memory, previous), ("read", memory, bitmap)])
                self.assertEqual(native.gdi32.SelectObject.call_args_list,
                                 [mock.call(memory, bitmap), mock.call(memory, previous)])
                native.gdi32.DeleteDC.assert_called_with(memory)
                native.gdi32.DeleteObject.assert_called_with(bitmap)
                native.user32.ReleaseDC.assert_called_with(0, screen)

    def test_link_click_checks_the_owned_window_at_the_physical_cursor(self) -> None:
        native = native_input_boundary()
        run = g.Run(exe=Path("tze_hud.exe"), out=Path("."), injector="sendinput", owned_pids=[4242])
        hud, browser, process = 0x123456780, 0x123456781, 0x123456782
        target = (891, 106)
        events = []
        run.inj = native.SendInput(lambda: events.append("ownership guard"))
        native.user32.SendInput.side_effect = lambda *args: events.append("SendInput") or args[0]

        def cursor(point):
            events.append("cursor observation")
            if actual is None:
                return 0
            point._obj.x, point._obj.y = actual
            return 1

        def window_at(point):
            self.assertEqual((point.x, point.y), actual)
            return point_hwnd

        def owner(hwnd, pid):
            if hwnd not in (hud, browser):
                return 0
            if hwnd == browser and unavailable == "stale" and native.kernel32.CloseHandle.called:
                return 0  # The sampled window went away during the lookup.
            pid._obj.value = 4242 if hwnd == hud else 9900
            return 1

        def class_for_window(hwnd, buffer, size):
            self.assertEqual(hwnd, browser)
            self.assertEqual(size, 256)
            buffer.value = "Fixture_Window"
            return len(buffer.value)

        def image_for_process(handle, flags, buffer, length):
            self.assertEqual((handle, flags), (process, 0))
            self.assertEqual(length._obj.value, len(buffer))
            if unavailable == "image":
                return 0
            if unavailable == "error":
                raise OSError("diagnostic unavailable")
            buffer.value = r"C:\private-fixture\other-user\point-owner.exe"
            length._obj.value = len(buffer.value)
            return 1

        native.user32.GetCursorPos.side_effect = cursor
        native.user32.WindowFromPoint.side_effect = window_at
        native.user32.GetWindowThreadProcessId.side_effect = owner
        native.user32.GetClassNameW.side_effect = class_for_window
        native.kernel32.QueryFullProcessImageNameW.side_effect = image_for_process
        diagnostics = {"window_class": "Fixture_Window", "image_basename": "point-owner.exe"}
        cases = (
            ("owned", (892, 105), hud, hud, None, None),
            ("foreign point", target, browser, hud, None, diagnostics),
            ("access denied", target, browser, hud, "process", {"window_class": "Fixture_Window"}),
            ("image unavailable", target, browser, hud, "image", {"window_class": "Fixture_Window"}),
            ("native lookup error", target, browser, hud, "error", None),
            ("stale foreign window", target, browser, hud, "stale", None),
            ("late foreign foreground", target, hud, browser, None, None),
            ("unknown pointer window", target, None, hud, None, None),
            ("unknown cursor", None, None, hud, None, None),
            ("wrong point", (10, 20), browser, hud, None, None),
        )
        for case, actual, point_hwnd, foreground, unavailable, expected_details in cases:
            with self.subTest(case=case), mock.patch.object(g, "WIN", native, create=True), \
                    mock.patch.object(native.ctypes, "get_last_error", return_value=0, create=True):
                events.clear()
                run.timeline.clear()
                run.inj.calls.clear()
                for call in (native.user32.GetClassNameW, native.kernel32.OpenProcess,
                             native.kernel32.QueryFullProcessImageNameW, native.kernel32.CloseHandle):
                    call.reset_mock()
                native.kernel32.OpenProcess.return_value = 0 if unavailable == "process" else process
                native.user32.GetForegroundWindow.return_value = foreground
                if case == "owned":
                    run.click_link(target, repeat=2)
                    self.assertEqual(events, ["ownership guard", "cursor observation", "SendInput"])
                    self.assertEqual(run.inj.calls[-1]["sent"], 4)
                else:
                    with self.assertRaises(g.ScenarioFailed) as refusal:
                        run.click_link(target, repeat=2)
                    self.assertEqual(events, ["ownership guard", "cursor observation"])
                    self.assertEqual(run.inj.calls, [])
                    self.assertEqual(refusal.exception.step, "owned HUD at the link click target")
                    self.assertEqual(refusal.exception.last.get("point_owner_details"), expected_details)
                if expected_details or unavailable in {"error", "stale"}:
                    native.kernel32.OpenProcess.assert_called_once_with(0x1000, False, 9900)
                    if unavailable == "process":
                        native.kernel32.QueryFullProcessImageNameW.assert_not_called()
                        native.kernel32.CloseHandle.assert_not_called()
                    else:
                        native.kernel32.CloseHandle.assert_called_once_with(process)
                else:
                    native.user32.GetClassNameW.assert_not_called()
                    native.kernel32.OpenProcess.assert_not_called()
                observation = run.timeline[-1]["click_target_before_send"]
                self.assertEqual(observation["foreground"]["hwnd"], foreground)
                self.assertEqual(observation["cursor"], list(actual) if actual else None)
                window = observation["at_cursor"]
                if point_hwnd is None:
                    self.assertIsNone(window)
                else:
                    self.assertEqual(window, {"hwnd": point_hwnd, "pid": 4242 if point_hwnd == hud else 9900})
        native.user32.GetWindowTextW.assert_not_called()

        events.clear()
        run.timeline.clear()
        with mock.patch.object(run.inj, "guard", side_effect=g.Refused("foreign foreground")), \
                self.assertRaises(g.Refused):
            run.click_link(target)
        self.assertEqual(events, [])
        self.assertEqual(run.timeline, [])

    def test_card_link_rearms_before_any_input_and_refuses_unstable_targets(self) -> None:
        hud, browser, auxiliary = 0x123456780, 0x123456781, 0x123456782
        point = (891, 106)
        status = {"pid": 4242, "portals": [], "widgets": [], "notifications": [{
            "s": "zone:notification-area", "key": "gesture-card-link", "state": "shown",
            "actions": [{"label": "Open test page", "kind": "url", "rect": {"x": 784, "y": 90, "w": 214, "h": 32}}],
        }]}
        changed = copy.deepcopy(status)
        changed["notifications"][0]["actions"][0]["rect"]["x"] += 4
        mapped_point_loss = ("late point recovers", "late move recovers", "late point persists", "HUD replaced after late loss",
                             "HUD PID changed after late loss", "card moved after late loss")
        cases = ("covered", "brief native safe sample", "foreground lost before publish", "deadline",
                 "expired during native recheck", "expired during guard",
                 "expired at cursor sample", "stale HUD handle", "card moved", "late takeover", "late cursor recovers",
                 "late foreground recovers", "zero events", "partial click", "native result unavailable", *mapped_point_loss)
        for case in cases:
            with self.subTest(case=case):
                native = native_input_boundary()
                run = g.Run(exe=Path("tze_hud.exe"), out=Path("."), injector="sendinput", owned_pids=[4242])
                run.smoke = mock.Mock(url="http://127.0.0.1:5555/mcp")
                run.inj = native.SendInput(run.guard)
                now = 0.0
                recovered_at = float("inf")
                scenario_entry = case == "foreground lost before publish"
                foreground = browser if scenario_entry else hud
                initially_parked = {
                    "covered", "brief native safe sample", "deadline", "stale HUD handle", "card moved",
                    "expired during native recheck", "late move recovers",
                }
                cursor = (1, 1) if case in initially_parked or scenario_entry else point
                cursor_samples = 0
                point_samples = 0
                published = False
                presses = []

                def sleep(seconds):
                    nonlocal now
                    now += seconds

                def status_at():
                    nonlocal now
                    if case == "expired during guard" and cursor_samples:
                        now = 0.1
                    if scenario_entry:
                        return {
                            **status, "notifications": status["notifications"] if published else [],
                            "frames_presented": int(published), "idle_since_ms": 500,
                            "link_launches": int(bool(presses)), "link_feedback": "opened" if presses else None,
                        }
                    if case == "HUD PID changed after late loss" and point_samples >= 4:
                        return {**status, "pid": 9999}
                    if (case == "card moved" and now >= 0.04
                            or case == "card moved after late loss" and point_samples >= 4):
                        return changed
                    return status

                def tool(name, _payload, **_kwargs):
                    nonlocal published
                    if name == "hud_publish":
                        self.assertEqual(foreground, browser)
                        native.user32.SendInput.assert_not_called()
                        published = True
                    else:
                        self.assertEqual(name, "hud_input")
                    return False, {}

                def window_pid(handle, output):
                    self.assertIn(handle, (hud, browser, auxiliary))
                    output._obj.value = 9900 if handle == browser or case == "stale HUD handle" else 4242
                    return 1

                def bounds(handle, output):
                    rect = output._obj
                    rect.left, rect.top, rect.right, rect.bottom = (0, 0, 1024 if handle == hud else 50, 768)
                    return True

                def raise_window(*args):
                    nonlocal recovered_at
                    self.assertEqual(args, (hud, 0, 0, 0, 0, 0, 0x4213))
                    if case not in {"deadline", "late point persists"}:
                        recovered_at = now + 0.02
                    return 1  # An accepted request alone must not authorize input.

                def foreground_window(handle):
                    nonlocal foreground
                    self.assertEqual(handle, hud)
                    foreground = hud
                    return 1

                def cursor_pos(output):
                    nonlocal cursor_samples, foreground, now
                    cursor_samples += 1
                    output._obj.x, output._obj.y = cursor
                    if case == "expired at cursor sample" and cursor_samples == 2:
                        now = 0.1
                    if case == "late foreground recovers" and cursor_samples == 1:
                        foreground = browser
                    return 1

                def window_at(coords):
                    nonlocal now, point_samples, recovered_at
                    point_samples += 1
                    if case == "expired during native recheck" and point_samples == 2:
                        now = 0.1
                    if case == "brief native safe sample" and point_samples == 2:
                        return hud  # The first rearm's own check sees no work to do.
                    # Samples 1–2 establish readiness. The pre-motion cursor read is third,
                    # followed by the mapped-point guard and finally the button cursor guard.
                    if ((case in mapped_point_loss and point_samples == 4)
                            or (case == "late cursor recovers" and point_samples == 5)):
                        recovered_at = float("inf")
                    return browser if ((coords.x, coords.y) == point
                                       and (now < recovered_at or (case == "late takeover" and cursor_samples >= 2))) else hud

                def owned_windows(_pid):
                    return [auxiliary] if case == "HUD replaced after late loss" and point_samples >= 4 else [auxiliary, hud]

                def send(count, items, _size):
                    nonlocal cursor
                    if items[0].mi.dwFlags & native.MOUSE_MOVE:
                        self.assertGreaterEqual(now, recovered_at + 0.02 - 1e-9,
                                                "the pointer must wait for consecutive owned-point samples")
                        cursor = point
                        return count
                    if not scenario_entry:
                        self.assertLess(now, 0.1)
                    self.assertEqual(foreground, hud)
                    self.assertGreaterEqual(now, recovered_at + (0.02 if recovered_at else 0) - 1e-9)
                    presses.append((now, count))
                    if case == "native result unavailable":
                        raise OSError("native result unavailable")
                    return {"partial click": 1, "zero events": 0}.get(case, count)

                if cursor == point or case == "late move recovers":
                    recovered_at = 0.0
                native.user32.IsWindowVisible.return_value = True
                native.user32.GetWindowThreadProcessId.side_effect = window_pid
                native.user32.GetWindowRect.side_effect = bounds
                native.user32.GetForegroundWindow.side_effect = lambda: foreground
                native.user32.GetCursorPos.side_effect = cursor_pos
                native.user32.WindowFromPoint.side_effect = window_at
                native.user32.SetForegroundWindow.side_effect = foreground_window
                native.user32.SetWindowPos.side_effect = raise_window
                native.user32.GetClassNameW.return_value = 0
                native.kernel32.OpenProcess.return_value = 0
                native.user32.SendInput.side_effect = send
                run.smoke.call.side_effect = tool
                with mock.patch.object(g, "WIN", native), mock.patch.object(run, "status", side_effect=status_at), \
                        mock.patch.object(native, "_windows_of", side_effect=owned_windows), \
                        mock.patch.object(native, "screen_size", return_value=(1024, 768)), \
                        mock.patch.object(native.ctypes, "get_last_error", return_value=0, create=True), \
                        mock.patch.object(g, "pid_alive", return_value=True), \
                        mock.patch.dict(g.os.environ, {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted"}), \
                        mock.patch.object(g.time, "monotonic", side_effect=lambda: now), \
                        mock.patch.object(g.time, "sleep", side_effect=sleep):
                    def attempt():
                        return g.press_hosted_card_link(run, "gesture-card-link", "Open test page", point,
                                                        deadline=0.1, press="second press")

                    recovery_phases = {
                        "late point recovers": "button mapped point",
                        "late move recovers": "move mapped point",
                        "late cursor recovers": "button cursor",
                        "late foreground recovers": "button foreground guard",
                    }
                    if scenario_entry:
                        g.scenario_card_link(run)
                        self.assertTrue(published)
                        self.assertEqual([call["sent"] for call in run.inj.calls], [1, 2, 2])
                        self.assertLess(presses[1][0] - presses[0][0], 1.8)
                        native.user32.SetForegroundWindow.assert_called_once_with(hud)
                        native.user32.SetWindowPos.assert_called_once()
                    elif case in {"covered", "brief native safe sample"}:
                        self.assertEqual(attempt(), presses[0][0])
                        self.assertEqual([call["requested"] for call in run.inj.calls], [1, 2])
                        self.assertEqual([count for _, count in presses], [2])
                        native.user32.SetWindowPos.assert_called_once()
                        native.user32.SetForegroundWindow.assert_not_called()
                    elif case in recovery_phases:
                        self.assertEqual(attempt(), presses[0][0])
                        sent = [1, 2] if case == "late move recovers" else [2]
                        self.assertEqual([call["sent"] for call in run.inj.calls], sent)
                        self.assertEqual([count for _, count in presses], [2])
                        self.assertEqual(native.user32.SendInput.call_count, len(sent))
                        lost, rearm, final = run.timeline[-3:]
                        self.assertEqual(lost["guard_phase"], recovery_phases[case])
                        self.assertEqual(final["step"], "link click target before SendInput")
                        if case in mapped_point_loss:
                            self.assertEqual(len(run.timeline), 3, "first refusal precedes the final cursor snapshot")
                            self.assertEqual(lost["observed"]["card_link_point"], {
                                "at_point": {"hwnd": browser, "pid": 9900}, "foreground": {"hwnd": hud, "pid": 4242},
                            })
                        if case == "late foreground recovers":
                            self.assertEqual(rearm["step"], "card link second press requested activate")
                            native.user32.SetForegroundWindow.assert_called_once_with(hud)
                            native.user32.SetWindowPos.assert_not_called()
                        else:
                            self.assertEqual(rearm["step"], "card link second press requested raise")
                            native.user32.SetWindowPos.assert_called_once()
                            native.user32.SetForegroundWindow.assert_not_called()
                    elif case == "HUD PID changed after late loss":
                        with self.assertRaisesRegex(g.Refused, "is not the owned HUD pid"):
                            attempt()
                        native.user32.SendInput.assert_not_called()
                        native.user32.SetWindowPos.assert_not_called()
                    elif case == "native result unavailable":
                        with self.assertRaisesRegex(OSError, "native result unavailable"):
                            attempt()
                        native.user32.SendInput.assert_called_once()
                        self.assertEqual([count for _, count in presses], [2])
                        self.assertEqual(run.inj.calls, [])
                    elif case == "partial click":
                        later = mock.Mock()
                        def card(_run):
                            attempt()

                        with mock.patch.object(run, "snapshot"), \
                                mock.patch.dict(g.SCENARIOS, {"card": card, "later": later}, clear=True), \
                                self.assertRaises(g.PartialButtonBatch) as partial:
                            g.run_scenarios(run, ["card", "later"])
                        self.assertEqual([r["outcome"] for r in partial.exception.results], ["FAIL"])
                        later.assert_not_called()
                        self.assertEqual([count for _, count in presses], [2], "the click must not be retried")
                        self.assertEqual(run.inj.calls[-1]["sent"], 1)
                    else:
                        with self.assertRaises(g.ScenarioFailed) as failed:
                            attempt()
                        if case == "zero events":
                            self.assertEqual(failed.exception.last["sendinput"]["sent"], 0)
                            native.user32.SendInput.assert_called_once()
                        else:
                            self.assertEqual(presses, [])
                            native.user32.SendInput.assert_not_called()
                        if case in {"deadline", "expired during native recheck", "expired during guard",
                                    "expired at cursor sample", "stale HUD handle", "late point persists", "late takeover"}:
                            self.assertEqual(now, 0.1)
                        if case in {"deadline", "late point persists"}:
                            self.assertEqual(failed.exception.last["card_link_point"]["at_point"]["pid"], 9900)
                            native.user32.SetWindowPos.assert_called_once()
                        elif case in {"stale HUD handle", "expired during native recheck"}:
                            native.user32.SetWindowPos.assert_not_called()
                            native.user32.SetForegroundWindow.assert_not_called()
                        elif case in {"card moved", "card moved after late loss"}:
                            self.assertEqual(failed.exception.last["current_point"], (895, 106))
                            if case == "card moved after late loss":
                                native.user32.SetWindowPos.assert_not_called()
                        elif case == "HUD replaced after late loss":
                            self.assertEqual(failed.exception.step, "same owned fullscreen HUD before second press")
                            native.user32.SetWindowPos.assert_not_called()
                        elif case == "late takeover":
                            losses = [step for step in run.timeline if step.get("guard_phase") == "button cursor"]
                            self.assertEqual(len(losses), 1)
                            self.assertEqual(losses[0]["observed"]["click_target_before_send"]["at_cursor"]["pid"], 9900)

    def test_hosted_card_link_classifies_post_press_failure_without_retrying(self) -> None:
        hud, browser, process = 0x123456780, 0x123456781, 0xABC0
        point = (891, 106)
        base_status = {
            "pid": 4242, "portals": [], "widgets": [], "frames_presented": 1, "idle_since_ms": 500,
            "link_launches": 2, "link_feedback": None, "window_activations": 0,
            "notifications": [{
                "s": "zone:notification-area", "key": "gesture-card-link", "state": "shown", "guarded": False,
                "actions": [{"label": "Open test page", "kind": "url",
                             "rect": {"x": 784, "y": 90, "w": 214, "h": 32}}],
            }],
        }
        cases = (
            ("foreign_z_order_theft", point, browser, browser, True, "foreign_z_order_theft", True),
            ("below_normal_only", point, hud, hud, True, "foreign_z_order_theft", False),
            ("owned_target_unchanged", point, hud, hud, False, "owned_target_unchanged", False),
            ("target_changed_after_send", (10, 20), hud, hud, False, "target_changed_after_send", False),
            ("observation_unavailable", point, hud, hud, False, "observation_unavailable", False),
            ("status_probe_error", point, hud, hud, False, "owned_target_unchanged", False),
            ("unexpected_diagnostic_error", point, hud, hud, False, "observation_unavailable", False),
        )
        for case, post_cursor, post_point_hwnd, post_fg_hwnd, post_below_normal, expected_class, expect_owner in cases:
            with self.subTest(case=case):
                native = native_input_boundary()
                run = g.Run(exe=Path("tze_hud.exe"), out=Path("."), injector="sendinput", owned_pids=[4242])
                run.smoke = mock.Mock(url="http://127.0.0.1:5555/mcp")
                run.inj = native.SendInput(run.guard)
                now = 0.0
                published = False
                submitted_buttons = 0
                expect_timed_out = False

                def sleep(seconds):
                    nonlocal now
                    now += seconds

                def status_at():
                    if case == "status_probe_error" and expect_timed_out:
                        raise json.JSONDecodeError("malformed status", "{", 1)
                    below = post_below_normal if submitted_buttons else False
                    return {
                        **base_status,
                        "frames_presented": int(published),
                        "notifications": base_status["notifications"] if published else [],
                        "displays": [{"primary": True, "x": 0, "y": 0, "width": 1024, "height": 768,
                                      "window_state": {
                            "below_normal": below, "cloaked": False, "iconic": False,
                            "topmost": False, "visible": True,
                        }}],
                    }

                def tool(name, _payload, **_kwargs):
                    nonlocal published
                    if name == "hud_publish":
                        published = True
                    return False, {}

                def window_pid(handle, output):
                    if handle not in (hud, browser):
                        return 0
                    output._obj.value = 4242 if handle == hud else 9900
                    return 1

                def bounds(handle, output):
                    rect = output._obj
                    rect.left, rect.top, rect.right, rect.bottom = (0, 0, 1024 if handle == hud else 50, 768)
                    return True

                def cursor_pos(output):
                    if submitted_buttons and case == "observation_unavailable":
                        raise OSError("desktop unavailable")
                    if submitted_buttons and case == "unexpected_diagnostic_error":
                        raise RuntimeError("unexpected probe failure")
                    x, y = post_cursor if submitted_buttons else point
                    output._obj.x, output._obj.y = x, y
                    return 1

                def window_at(_coords):
                    return post_point_hwnd if submitted_buttons else hud

                def class_name(handle, buf, _size):
                    self.assertEqual(handle, browser)
                    buf.value = "Chrome_WidgetWin_1"
                    return len(buf.value)

                def image_name(_handle, _flags, buf, length):
                    buf.value = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
                    length._obj.value = len(buf.value)
                    return 1

                def send(count, items, _size):
                    nonlocal submitted_buttons
                    if not (items[0].mi.dwFlags & native.MOUSE_MOVE):
                        submitted_buttons += 1
                    return count

                native.user32.IsWindowVisible.return_value = True
                native.user32.GetWindowThreadProcessId.side_effect = window_pid
                native.user32.GetWindowRect.side_effect = bounds
                native.user32.GetForegroundWindow.side_effect = lambda: post_fg_hwnd if submitted_buttons else hud
                native.user32.GetCursorPos.side_effect = cursor_pos
                native.user32.WindowFromPoint.side_effect = window_at
                native.user32.GetClassNameW.side_effect = class_name
                native.kernel32.OpenProcess.return_value = process
                native.kernel32.QueryFullProcessImageNameW.side_effect = image_name
                native.user32.SendInput.side_effect = send
                run.smoke.call.side_effect = tool
                real_wait_until = g.wait_until

                def fake_wait_until(probe, **kwargs):
                    nonlocal expect_timed_out
                    try:
                        return real_wait_until(probe, **kwargs, clock=lambda: now, sleep=sleep)
                    except AssertionError:
                        expect_timed_out = True
                        raise

                with mock.patch.object(g, "WIN", native, create=True), \
                        mock.patch.object(run, "status", side_effect=status_at), \
                        mock.patch.object(native, "_windows_of", return_value=[hud]), \
                        mock.patch.object(native, "screen_size", return_value=(1024, 768)), \
                        mock.patch.object(native.ctypes, "get_last_error", return_value=0, create=True), \
                        mock.patch.object(g, "pid_alive", return_value=True), \
                        mock.patch.dict(g.os.environ, {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted"}), \
                        mock.patch.object(g.time, "monotonic", side_effect=lambda: now), \
                        mock.patch.object(g.time, "sleep", side_effect=sleep), \
                        mock.patch.object(g, "wait_until", side_effect=fake_wait_until), \
                        self.assertRaises(g.ScenarioFailed) as failed:
                    g.scenario_card_link(run)

                self.assertEqual(failed.exception.step, "one accepted link launch")
                self.assertEqual(submitted_buttons, 1, "must never submit a second button press")
                self.assertEqual([call["sent"] for call in run.inj.calls], [2])
                native.user32.SetForegroundWindow.assert_not_called()
                native.user32.SetWindowPos.assert_not_called()

                before_entries = [e for e in run.timeline if e.get("step") == "link click target before SendInput"]
                after_entries = [e for e in run.timeline if e.get("step") == "link click target after failed launch"]
                self.assertEqual(len(before_entries), 1)
                self.assertEqual(before_entries[0]["click_target_before_send"]["at_cursor"],
                                 {"hwnd": hud, "pid": 4242})

                last = failed.exception.last
                self.assertEqual(last["link_launches"], 2)
                self.assertEqual(last["post_press_classification"], expected_class)
                if case == "unexpected_diagnostic_error":
                    self.assertEqual(len(after_entries), 0)
                    self.assertIn("unexpected probe failure", last["post_press_observation_error"])
                    self.assertNotIn("click_target_after_send", last)
                else:
                    self.assertEqual(len(after_entries), 1)
                    self.assertEqual(last["expected_hwnd"], hud)
                    self.assertEqual(after_entries[0]["post_press_classification"], expected_class)
                    if case == "status_probe_error":
                        self.assertIsNone(last["window_state"])
                    else:
                        self.assertEqual(last["window_state"]["below_normal"], post_below_normal)
                    if case == "observation_unavailable":
                        self.assertIn("desktop unavailable", last["post_press_observation_error"])
                        self.assertNotIn("click_target_after_send", last)
                    else:
                        self.assertEqual(last["click_target_after_send"]["at_point"]["hwnd"], post_point_hwnd)
                        self.assertEqual(last["click_target_after_send"]["foreground"]["hwnd"], post_fg_hwnd)
                if expect_owner:
                    expected_details = {"window_class": "Chrome_WidgetWin_1", "image_basename": "msedge.exe"}
                    self.assertEqual(last["point_owner_details"], expected_details)
                    self.assertEqual(last["foreground_owner_details"], expected_details)
                    native.kernel32.OpenProcess.assert_called_once_with(0x1000, False, 9900)
                else:
                    self.assertNotIn("point_owner_details", last)
                    native.kernel32.OpenProcess.assert_not_called()

    def test_a_refused_guard_keeps_earlier_outcomes(self) -> None:
        run = mock.Mock(out=Path("unused"))
        run.clear_publications.return_value = []
        first = mock.Mock(__doc__="first scenario")

        def second(_run):
            raise g.Refused("the foreground window belongs to pid 7, not an owned process")

        third = mock.Mock(__doc__="third scenario")
        with mock.patch.dict(g.SCENARIOS, {"first": first, "second": second, "third": third}, clear=True), \
                contextlib.redirect_stdout(io.StringIO()), self.assertRaises(g.Refused) as refused:
            g.run_scenarios(run, ["first", "second", "third"])
        outcomes = [(r["scenario"], r["outcome"]) for r in refused.exception.results]
        self.assertEqual(outcomes, [("first", "PASS"), ("second", "FAIL")])
        self.assertIn("not an owned process", refused.exception.results[1]["step"])
        third.assert_not_called()

    def test_failed_diagnostic_keeps_original_result_and_next_scenario(self) -> None:
        cases = [(g.ScenarioFailed("original failure", {"marker": 1}),
                  "original failure", {"marker": 1})]
        for stderr in ("x" * 5000 + "provider failure", b"provider \xff failure", None):
            expected = stderr.decode("utf-8", errors="replace") if isinstance(stderr, bytes) else stderr or ""
            cases.append((g.subprocess.CalledProcessError(1, ["powershell.exe", "-Command", "script"],
                                                        stderr=stderr),
                          "CalledProcessError: powershell.exe exited 1",
                          {"exit_code": 1, "stderr": expected[-4096:]}))
        for failure, step, last in cases:
            with self.subTest(failure=type(failure).__name__, stderr=getattr(failure, "stderr", None)):
                run = mock.Mock(out=Path("unused"))
                run.clear_publications.return_value = []
                run.screen_grab.side_effect = OSError("capture unavailable")

                def first(_run):
                    raise failure

                second = mock.Mock(__doc__="second scenario")
                with mock.patch.dict(g.SCENARIOS, {"first": first, "second": second}, clear=True), \
                        contextlib.redirect_stdout(io.StringIO()):
                    results = g.run_scenarios(run, ["first", "second"])
                self.assertEqual([result["outcome"] for result in results], ["FAIL", "PASS"])
                self.assertEqual(results[0]["last"], last)
                self.assertEqual(results[0]["step"], step)
                self.assertIn("capture unavailable", results[0]["diagnostic_error"])
                second.assert_called_once_with(run)

    def test_owned_hud_or_helper_foreground_passes(self) -> None:
        g.check_owned_windows(**WIN_OWNED)
        g.check_owned_windows(**{**WIN_OWNED, "foreground_pid": 77})

    def test_refuses_off_a_ci_vm(self) -> None:
        for value in (None, "", "false", "1"):
            with self.subTest(value=value), self.assertRaisesRegex(g.Refused, "only on a CI VM"):
                g.check_owned_windows(**{**WIN_OWNED, "github_actions": value})

    def test_refuses_a_foreground_window_it_does_not_own(self) -> None:
        with self.assertRaisesRegex(g.Refused, "foreground window belongs to pid 9"):
            g.check_owned_windows(**{**WIN_OWNED, "foreground_pid": 9})

    def test_refuses_borrowed_url_and_foreign_or_missing_hud(self) -> None:
        with self.assertRaisesRegex(g.Refused, "borrowed"):
            g.check_owned_windows(**{**WIN_OWNED, "url": "http://192.0.2.7:9090/mcp"})
        with self.assertRaisesRegex(g.Refused, "not the owned HUD"):
            g.check_owned_windows(**{**WIN_OWNED, "status_pid": 999})
        with self.assertRaisesRegex(g.Refused, "no owned HUD"):
            g.check_owned_windows(**{**WIN_OWNED, "owned_hud_pid": None})

    def test_a_refused_start_never_kills_a_running_hud(self) -> None:
        # Refusing because someone's HUD is running must not then "clean it up".
        run = g.Run(exe=Path("tze_hud.exe"), out=Path("."), injector="sendinput")
        with mock.patch.object(g, "WINDOWS", True), \
                mock.patch.object(g, "windows_huds", return_value=[1234]), \
                mock.patch.dict(g.os.environ, {"GITHUB_ACTIONS": "true"}), \
                mock.patch.object(g, "kill_pid") as kill:
            with self.assertRaisesRegex(g.Refused, "already running"):
                run.start()
            self.assertEqual(run.stop() if run.home else [], [])
            self.assertEqual(run._strays(), [])
        kill.assert_not_called()

    def test_start_refuses_off_a_ci_vm_before_creating_anything(self) -> None:
        run = g.Run(exe=Path("tze_hud.exe"), out=Path("."), injector="sendinput")
        with mock.patch.dict(g.os.environ, {"GITHUB_ACTIONS": ""}), \
                mock.patch.object(g, "windows_huds") as huds:
            with self.assertRaisesRegex(g.Refused, "only on a CI VM"):
                run.start()
        huds.assert_not_called()
        self.assertIsNone(run.home)


    def test_sendinput_guard_runs_before_every_injection_including_relative_motion(self) -> None:
        # Load the real boundary with fake DLL handles; no OS input is possible.
        native = native_input_boundary()
        injector = native.SendInput(lambda: g.check_owned_windows(**{**WIN_OWNED, "foreground_pid": 9}))
        actions = (lambda: injector.move_abs(1, 2), lambda: injector.move_relative(3, 4),
                   lambda: injector.click(), lambda: injector.click(3), lambda: injector.button(True), lambda: injector.key("Tab"),
                   lambda: injector.key_state("shift", True), lambda: injector.type_unicode("x"))
        for action in actions:
            with self.assertRaises(g.Refused):
                action()
        native.user32.SendInput.assert_not_called()

    def test_native_capture_observes_only_a_unique_primary_overlay(self) -> None:
        native = native_input_boundary()
        for case in ("capture", "passthrough", "activating", "no-overlay", "ambiguous"):
            with self.subTest(case=case):
                rows = {11: ([5, 5, 100, 100], 0), 12: ([0, 0, 1024, 768], 0)}
                if case != "no-overlay":
                    rows[13] = ([0, 0, 1024, 768], 0x8 | (0 if case == "activating" else 0x08000000) | (0x20 if case == "passthrough" else 0))
                if case == "ambiguous":
                    rows[14] = ([0, 0, 1024, 768], 0x8)

                def bounds(hwnd, output):
                    rect = output._obj
                    rect.left, rect.top, rect.right, rect.bottom = rows[hwnd][0]
                    return True

                native.user32.GetWindowRect.side_effect = bounds
                native.user32.GetWindowLongPtrW.side_effect = lambda hwnd, _: rows[hwnd][1]
                with mock.patch.object(native, "_windows_of", return_value=list(rows)), \
                        mock.patch.object(native, "screen_size", return_value=(1024, 768)):
                    result = native.pointer_capture_state(4242)
                expected = {"capture": True, "passthrough": False, "activating": True, "no-overlay": None, "ambiguous": None}[case]
                self.assertIs(result["capturing"], expected)
                self.assertIs(result["no_activate"], None if case in {"no-overlay", "ambiguous"} else case != "activating")
                self.assertEqual(len(result["windows"]), len(rows))
                self.assertEqual(result["matching_overlays"], 0 if case == "no-overlay" else 2 if case == "ambiguous" else 1)

    def test_alt_tab_keeps_bounded_foreground_evidence_on_timeout(self) -> None:
        run = g.Run(exe=Path("tze_hud.exe"), out=Path("."), injector="sendinput",
                    owned_pids=[4242], helper_pids=[77, 78, 79])
        before = {"hwnd": 0x123456780, "pid": 77}
        foreign = {"hwnd": 0x123456781, "pid": 9900}
        win = mock.Mock()
        win.foreground_identity.side_effect = [before, foreign]
        alive = {4242, 77, 78}
        with mock.patch.object(g, "WIN", win, create=True), \
                mock.patch.object(g, "pid_alive", side_effect=alive.__contains__), \
                mock.patch.object(g, "SETTLE_S", 0), \
                mock.patch.object(run, "key") as key, \
                self.assertRaisesRegex(g.ScenarioFailed, "real Alt-Tab reaches an owned editor") as failure:
            g.alt_tab_to_owned_editor(run, {77, 78}, 2)
        key.assert_called_once_with("alt+Tab")
        self.assertEqual(run.timeline[-1]["alt_tab_foreground"], failure.exception.last)
        self.assertEqual(failure.exception.last, {
            "attempt": 2, "before": before, "last": foreign, "eligible_editor_pids": [77, 78],
            "live_owned_pids_before": [77, 78, 4242], "live_owned_pids_after": [77, 78, 4242],
        })

    def test_tray_prepares_only_foreign_foreground_and_keeps_the_input_guard(self) -> None:
        status = {"pid": 4242, "hide_hotkey": {"registered": True, "chord": "Ctrl+Shift+F8"},
                  "tray": {"registered": True, "hwnd": 99, "icon_id": 1, "tooltip": "First\nSecond"}}
        for initial, steals_after_prep in ((9900, False), (77, False), (9900, True)):
            with self.subTest(initial=initial, steals_after_prep=steals_after_prep):
                run = g.Run(exe=Path("tze_hud.exe"), out=Path("."), injector="sendinput",
                            owned_pids=[4242], helper_pids=[77])
                run.smoke = mock.Mock(url="http://127.0.0.1:5555/mcp")
                foreground = initial
                events = []
                win = mock.Mock()
                win.foreground_pid.side_effect = lambda: foreground
                win.tray_rect.return_value = None

                def bring_to_front(pid):
                    nonlocal foreground
                    self.assertEqual(pid, run.pid)
                    foreground = pid
                    events.append(("foreground", pid))

                def mark():
                    nonlocal foreground
                    if steals_after_prep:
                        foreground = 9900

                def guarded_key(chord):
                    run.guard()
                    events.append((chord, foreground))

                win.bring_to_front.side_effect = bring_to_front
                run.inj = mock.Mock()
                run.inj.key.side_effect = guarded_key
                with mock.patch.object(g, "WIN", win, create=True), \
                        mock.patch.object(g, "pid_alive", return_value=True), \
                        mock.patch.dict(g.os.environ, {"GITHUB_ACTIONS": "true"}), \
                        mock.patch.object(run, "mark", side_effect=mark), \
                        mock.patch.object(run, "status", return_value=status), \
                        mock.patch.object(run, "expect", return_value=status), \
                        mock.patch.object(run, "settle", return_value={"frames_presented": 1, "idle_since_ms": 300}), \
                        mock.patch.object(run, "observe_for"):
                    if steals_after_prep:
                        with self.assertRaisesRegex(g.Refused, "foreground window belongs to pid 9900"):
                            g.scenario_tray(run)
                        self.assertEqual(events, [("foreground", 4242)])
                        win.tray_rect.assert_not_called()
                    else:
                        g.scenario_tray(run)
                        if initial == 77:
                            self.assertEqual(events, [("ctrl+shift+f8", 77), ("ctrl+shift+f8", 77),
                                                      ("foreground", 4242)])
                        else:
                            self.assertEqual(events, [("foreground", 4242), ("ctrl+shift+f8", 4242),
                                                      ("ctrl+shift+f8", 4242)])

    def test_tray_rect_requires_documented_success_and_owned_icon(self) -> None:
        native = native_input_boundary()

        def owner(_hwnd, output):
            output._obj.value = 4242
            return 1

        def bounds(_hwnd, output):
            rect = output._obj
            rect.left, rect.top, rect.right, rect.bottom = (0, 728, 1024, 768)
            return True

        native.user32.GetWindowThreadProcessId.side_effect = owner
        native.user32.FindWindowW.return_value = 11
        native.user32.IsWindowVisible.return_value = True
        native.user32.GetWindowRect.side_effect = bounds
        native.user32.WindowFromPoint.return_value = 12
        native.user32.IsChild.return_value = True
        tooltip = "No questions\nNo agents"
        identity = {"name": tooltip, "control_type": "ControlType.Button",
                    "offscreen": False, "enabled": True, "rect": [800, 728, 824, 760]}
        with mock.patch.object(native.subprocess, "run", return_value=mock.Mock(stdout=json.dumps(identity))) as query:
            for hresult in (-1, 1, 0):
                def locate(_identity, output):
                    rect = output._obj
                    rect.left, rect.top, rect.right, rect.bottom = (800, 728, 824, 760)
                    return hresult

                native.shell32.Shell_NotifyIconGetRect.side_effect = locate
                with self.subTest(hresult=hresult):
                    self.assertEqual(native.tray_rect(99, 1, 4242, expected_tooltip=tooltip),
                                     (800, 728, 824, 760) if hresult == 0 else None)
            # S_OK and the taskbar parent also describe the overflow chevron.
            # Only the visible, enabled button carrying our tooltip is ours.
            for change in ({"name": "Show hidden icons"}, {"name": "another app"},
                           {"offscreen": True}, {"enabled": False},
                           {"control_type": "ControlType.Pane"},
                           {"rect": [0, 0, 10, 10]}):
                query.return_value.stdout = json.dumps({**identity, **change})
                with self.subTest(identity=change):
                    self.assertIsNone(native.tray_rect(99, 1, 4242, expected_tooltip=tooltip))
            query.return_value.stdout = json.dumps({**identity, "name": "No questions\r\nNo agents"})
            self.assertEqual(native.tray_rect(99, 1, 4242, expected_tooltip=tooltip), (800, 728, 824, 760))
            query.side_effect = native.subprocess.TimeoutExpired("powershell.exe", 10)
            with self.assertRaises(native.subprocess.TimeoutExpired):
                native.tray_rect(99, 1, 4242, expected_tooltip=tooltip)
            query.reset_mock()
            with self.assertRaises(ValueError):
                native.tray_rect(99, 1, 9, expected_tooltip=tooltip)
            query.assert_not_called()

    def test_modes_select_only_their_scenarios_and_refuse_mismatches(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            fake = mock.Mock(home=None, log=None, display="", port=0)
            fake.exe = Path("target/release-dev/tze_hud.exe")
            fake.timeline = []
            fake.owned_pids = []
            fake.pid = 4242
            fake.status.return_value = {
                "owner_away": {"away": False, "locked": False, "remote": False, "display": "on"},
            }
            fake.inj = None
            fake.smoke.ok.return_value = {}
            for mode, diagnostics in (("fullscreen", False), ("overlay", False), ("fullscreen", True)):
                with self.subTest(mode=mode, diagnostics=diagnostics), mock.patch.object(g, "WINDOWS", True), \
                        mock.patch.object(g, "Run", return_value=fake), \
                        mock.patch.object(g, "run_scenarios", return_value=[]) as scenarios, \
                        mock.patch.object(g, "write_step_summary"), contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(g.main(["--exe", "unused.exe", "--injector", "sendinput",
                                             "--window-mode", mode, "--out", directory,
                                             *(["--mouse-receipt-diagnostics"] if diagnostics else [])]), 0)
                    timeline = json.loads((Path(directory) / "timeline.json").read_text())
                    self.assertEqual("mouse_receipts" in timeline, diagnostics)
                    if diagnostics:
                        self.assertEqual(timeline["mouse_receipts"]["capture_status"], "unavailable")
                    selected = scenarios.call_args.args[1]
                    self.assertEqual("overlay-pointer" in selected, mode == "overlay")
                    self.assertEqual("overlay-shell" in selected, mode == "overlay")
                    self.assertEqual("overlay-topmost-drift" in selected, mode == "overlay")
                    self.assertEqual("tray" in selected, mode == "overlay")
                    self.assertEqual("tray-answer" in selected, mode == "overlay")
                    self.assertEqual("go-to-session" in selected, mode == "overlay")
                    self.assertEqual("card-copy" in selected, mode == "fullscreen")
                    self.assertEqual("card-reply" in selected, mode == "fullscreen")
                    self.assertEqual("card-reveal" in selected, mode == "fullscreen")
                    self.assertEqual("dock-roster" in selected, mode == "fullscreen")
                    self.assertEqual("drawer" in selected, mode == "fullscreen")
                    self.assertEqual("reply-latency-poll" in selected, mode == "fullscreen")
                    self.assertNotIn("reply-latency-push", selected)
                    self.assertNotIn("ten-session-load", selected)
                    self.assertEqual(len(selected), len(g.OVERLAY_SCENARIOS) if mode == "overlay" else 38)
                    # Real link handoffs can foreground a browser late, so they run
                    # after every other injecting scenario; MCP-only restart stays last.
                    self.assertEqual(selected[-3:] == ["portal-reading", "card-link", "restart"],
                                     mode == "fullscreen")
                    if mode == "overlay":
                        self.assertEqual(g.main(["--exe", "unused.exe", "--injector", "sendinput",
                                                 "--window-mode", mode, "--out", directory,
                                                 "overlay-shell", "tray", "overlay-pointer", "go-to-session"]), 0)
                        self.assertEqual(scenarios.call_args.args[1],
                                         ["tray", "overlay-pointer", "go-to-session", "overlay-shell"])
            for mode, scenario in (("fullscreen", "overlay-pointer"), ("fullscreen", "overlay-shell"),
                                   ("overlay", "composer")):
                with mock.patch.object(g, "WINDOWS", True), contextlib.redirect_stderr(io.StringIO()), \
                        self.assertRaises(SystemExit) as failure:
                    g.main(["--exe", "unused.exe", "--injector", "sendinput", "--window-mode", mode, scenario])
                self.assertEqual(failure.exception.code, 2)


class RequiredGateTests(unittest.TestCase):
    """hud-ljhku.16: only required scenarios (and harness failures that cost one its PASS) fail the run."""

    def test_only_listing_can_omit_the_executable(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), mock.patch.object(g, "Run") as run:
            self.assertEqual(g.main(["--list"]), 0)
            run.assert_not_called()
        self.assertIn("widget-hover", [line.split()[0] for line in out.getvalue().splitlines()])
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
            g.main(["widget-hover"])
        self.assertEqual(error.exception.code, 2)

    def gate(self, required, outcomes, *, refuse=None, mode="fullscreen", refusal=g.Refused, diagnostics=False):
        """`refuse` is how many scenarios finish before the harness refuses."""
        with tempfile.TemporaryDirectory() as directory:
            fake = mock.Mock(home=Path(directory), log=None, display="", port=0)
            fake.exe = Path("target/release-dev/tze_hud.exe")
            fake.timeline = []
            fake.owned_pids = []
            fake.pid = 4242
            fake.status.return_value = {
                "owner_away": {"away": False, "locked": False, "remote": False, "display": "on"},
            }
            fake.inj = None
            fake.smoke.ok.return_value = {}
            fake.stop.return_value = []

            def scenarios(_run, names):
                results = [{"scenario": n, "outcome": outcomes.get(n, "PASS"), "seconds": 0} for n in names]
                if refuse is not None:
                    err = refusal("input stopped")
                    err.results = results[:refuse]
                    raise err
                return results

            gate = [] if required is None else [f"--required={required}"]
            with mock.patch.object(g, "WINDOWS", True), mock.patch.object(g, "Run", return_value=fake), \
                    mock.patch.object(g, "run_scenarios", side_effect=scenarios) as run, \
                    contextlib.redirect_stdout(io.StringIO()):
                code = g.main(["--exe", "unused.exe", "--injector", "sendinput", "--window-mode", mode,
                               "--out", directory, *gate,
                               *(["--mouse-receipt-diagnostics"] if diagnostics else [])])
            verdict = json.loads((Path(directory) / "verdict.json").read_text())
            fake.stop.assert_called_once_with()
            return code, run.call_args.args[1] if run.call_args else None, verdict

    def test_required_scenarios_run_first_and_informational_follow_in_the_same_boot(self) -> None:
        _, names, _ = self.gate("keyboard,restart,composer", {})
        self.assertEqual(names[:2], ["composer", "keyboard"])
        self.assertEqual(names[-3:], ["portal-reading", "card-link", "restart"])
        self.assertEqual(len(names), len(set(names)))

    def test_exit_codes(self) -> None:
        cases = [
            ("informational failure passes and is listed", "composer", {"keyboard": "FAIL"}, None, 0),
            ("required failure fails", "composer", {"composer": "FAIL"}, None, 1),
            ("harness failure before a required scenario ran fails", "composer", {}, 0, 1),
            ("harness failure after every required scenario passed passes", "composer", {}, 1, 0),
            ("harness failure with nothing required in this mode passes", "overlay-pointer", {}, 0, 0),
            ("no --required keeps every scenario required", None, {"keyboard": "FAIL"}, None, 1),
        ]
        for label, required, outcomes, refuse, expected in cases:  # refuse: scenarios done first
            for diagnostics in (False, True):
                with self.subTest(label=label, diagnostics=diagnostics):
                    code, _, verdict = self.gate(required, outcomes, refuse=refuse, diagnostics=diagnostics)
                    self.assertEqual(code, expected)
                    self.assertEqual(verdict["blocking"], bool(expected))
        _, _, verdict = self.gate("composer", {"keyboard": "FAIL"})
        self.assertEqual(verdict["informational_failed"], ["keyboard"])
        code, _, verdict = self.gate("", {"tray": "FAIL"}, mode="overlay")
        self.assertEqual(code, 0)
        self.assertEqual(verdict["required"], [])
        self.assertEqual(verdict["informational_failed"], ["tray"])
        for refusal in (g.Refused, g.PartialButtonBatch):
            with self.subTest(refusal=refusal):
                code, _, verdict = self.gate("", {}, refuse=0, refusal=refusal)
                self.assertEqual(code, 0, "the fullscreen harness has no required scenario in this invocation")
                self.assertIs(verdict["partial_button_batch"], refusal is g.PartialButtonBatch)
        self.assertEqual(verdict["required_failed"], [])

    def test_unknown_required_name_is_a_usage_error(self) -> None:
        with mock.patch.object(g, "WINDOWS", True), contextlib.redirect_stderr(io.StringIO()), \
                self.assertRaises(SystemExit) as failure:
            g.main(["--exe", "unused.exe", "--injector", "sendinput", "--required", "no-such-scenario"])
        self.assertEqual(failure.exception.code, 2)

    def test_tier_w_refuses_when_owner_away_is_active_or_missing(self) -> None:
        for label, status, expected_code in (
            ("away display off", {"owner_away": {"away": True, "locked": False, "remote": False, "display": "off"}}, 1),
            ("owner_away null", {"owner_away": None}, 1),
            ("owner_away missing", {}, 1),
            ("owner_away clear", {"owner_away": {"away": False, "locked": False, "remote": False, "display": "on"}}, 0),
        ):
            with self.subTest(label=label), tempfile.TemporaryDirectory() as directory:
                fake = mock.Mock(home=Path(directory), log=None, display="", port=0)
                fake.exe = Path("target/release-dev/tze_hud.exe")
                fake.timeline = []
                fake.owned_pids = []
                fake.pid = 4242
                fake.status.return_value = status
                fake.inj = None
                fake.smoke.ok.return_value = {}
                fake.stop.return_value = []
                with mock.patch.object(g, "WINDOWS", True), mock.patch.object(g, "Run", return_value=fake), \
                        mock.patch.object(
                            g,
                            "run_scenarios",
                            return_value=[{"scenario": "composer", "outcome": "PASS", "seconds": 0}],
                        ) as scenarios, \
                        contextlib.redirect_stdout(io.StringIO()):
                    code = g.main([
                        "--exe", "unused.exe", "--injector", "sendinput", "--out", directory,
                        "--required=composer", "composer",
                    ])
                self.assertEqual(code, expected_code, label)
                if expected_code:
                    scenarios.assert_not_called()
                    verdict = json.loads((Path(directory) / "verdict.json").read_text())
                    self.assertIn("owner_away", verdict["harness_failure"])
                else:
                    scenarios.assert_called_once()

    def test_overlay_wrapper_passes_the_list_and_gates_setup_failure_on_it(self) -> None:
        for required, expected in ((None, 1), ("", 0), ("composer", 0), ("composer,tray", 1)):
            with self.subTest(required=required), tempfile.TemporaryDirectory() as directory, \
                    mock.patch.object(overlay.sys, "platform", "win32"), \
                    mock.patch.dict(overlay.os.environ, {"GITHUB_ACTIONS": "true", "WINDIR": directory}), \
                    mock.patch.object(overlay.hud_gestures, "windows_huds", return_value=[]), \
                    mock.patch.dict(sys.modules, {"winreg": mock.Mock()}), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                gate = [] if required is None else [f"--required={required}"]
                # No Vulkan loader under WINDIR: setup fails before any scenario.
                self.assertEqual(overlay.main(["--exe", "unused.exe", "--out", directory, *gate]), expected)
        with tempfile.TemporaryDirectory() as directory, mock.patch.object(overlay.sys, "platform", "win32"), \
                mock.patch.dict(overlay.os.environ, {"GITHUB_ACTIONS": "true", "WINDIR": directory}), \
                mock.patch.object(overlay.hud_gestures, "windows_huds", return_value=[]), \
                mock.patch.dict(sys.modules, {"winreg": mock.Mock()}), \
                mock.patch.object(overlay, "extract_driver", return_value=Path("icd.json")), \
                mock.patch.object(overlay, "registered_driver", return_value=contextlib.nullcontext()), \
                mock.patch.object(overlay.hud_gestures, "main", return_value=0) as scenarios, \
                contextlib.redirect_stdout(io.StringIO()):
            (Path(directory) / "System32").mkdir()
            (Path(directory) / "System32/vulkan-1.dll").write_bytes(b"")
            for gate in ([], ["--required="], ["--required=tray"]):
                with self.subTest(gate=gate):
                    self.assertEqual(overlay.main(["--exe", "x.exe", "--out", directory, *gate]), 0)
                    argv = scenarios.call_args.args[0]
                    self.assertEqual(argv[argv.index("--out") + 2:],
                                     [*gate, "tray", "go-to-session", "overlay-pointer", "tray-answer",
                                      "overlay-shell", "overlay-topmost-drift"])


class OverlayInstallerTests(unittest.TestCase):
    def test_archive_is_verified_before_extraction(self) -> None:
        for case in ("download-fails", "wrong-hash", "verified"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                archive = b"fixture download"

                def external(args, **kwargs):
                    if args[0] == "gh":
                        kwargs["stdout"].write(archive)
                        if case == "download-fails":
                            raise overlay.subprocess.CalledProcessError(7, args)
                    else:
                        (root / "x64").mkdir()
                        (root / "x64/lvp_icd.x86_64.json").write_text("{}")
                        (root / "x64/vulkan_lvp.dll").write_bytes(b"fixture driver")

                digest = "0" * 64 if case == "wrong-hash" else hashlib.sha256(archive).hexdigest()
                with mock.patch.object(overlay.subprocess, "run", side_effect=external) as external_run:
                    if case == "verified":
                        self.assertEqual(overlay.extract_driver(root, expected_sha256=digest),
                                         root / "x64/lvp_icd.x86_64.json")
                        self.assertEqual(external_run.call_count, 2)
                    else:
                        with self.assertRaises((RuntimeError, overlay.subprocess.CalledProcessError)):
                            overlay.extract_driver(root, expected_sha256=digest)
                        self.assertEqual(external_run.call_count, 1)
                        self.assertFalse((root / "x64").exists())

    def test_registration_cleanup_preserves_foreign_values_and_runs_on_failure(self) -> None:
        for case in ("success", "scenario-fails", "already-registered"):
            with self.subTest(case=case):
                registry = mock.Mock(KEY_READ=1, KEY_WRITE=2, KEY_WOW64_64KEY=4)
                # Fake only the Win32 registry boundary.
                registry.CreateKeyEx.return_value = mock.MagicMock()
                name = str(Path("unique-lavapipe.json").resolve())
                values = {"foreign-driver.json": 0}
                if case == "already-registered":
                    values[name] = 1

                def query(_key, value):
                    if value not in values:
                        raise FileNotFoundError(value)
                    return values[value], 4

                registry.QueryValueEx.side_effect = query
                registry.SetValueEx.side_effect = lambda _key, value, _reserved, _kind, data: values.__setitem__(value, data)
                registry.DeleteValue.side_effect = lambda _key, value: values.pop(value)
                if case == "already-registered":
                    with self.assertRaises(RuntimeError):
                        with overlay.registered_driver(Path(name), registry):
                            self.fail("must not enter with an existing value")
                    self.assertEqual(values[name], 1)
                    registry.DeleteValue.assert_not_called()
                elif case == "scenario-fails":
                    with self.assertRaisesRegex(RuntimeError, "scenario failed"):
                        with overlay.registered_driver(Path(name), registry):
                            self.assertEqual(values[name], 0)
                            raise RuntimeError("scenario failed")
                    self.assertNotIn(name, values)
                else:
                    with overlay.registered_driver(Path(name), registry):
                        self.assertEqual(values[name], 0)
                    self.assertNotIn(name, values)
                self.assertEqual(values["foreign-driver.json"], 0)


class OverlayShellDesktopTests(unittest.TestCase):
    def test_desktop_switch_requires_a_fresh_owned_capture_and_a_compositor_swatch(self) -> None:
        dark = (1, 1, bytes((0, 0, 0, 255)))
        magenta = (1, 1, bytes((255, 0, 255, 255)))
        for case in ("delayed-desktop", "desktop-blind", "foreign-after-capture", "no-compositor"):
            with self.subTest(case=case):
                clock = 0.0
                run = mock.Mock()
                run.frame.return_value = dark if case == "no-compositor" else magenta
                run.key.side_effect = OSError("test ends at the first switch chord")

                def sleep(seconds):
                    nonlocal clock
                    clock += seconds

                def wait(probe, **kwargs):
                    return wait_until(probe, **kwargs, clock=lambda: clock, sleep=sleep)

                def desktop():
                    if case == "desktop-blind" or (case == "delayed-desktop"
                                                   and win.desktop_rgba.call_count == 1):
                        return dark
                    return magenta

                def foreground():
                    return 303 if case == "foreign-after-capture" and win.desktop_rgba.called else 101

                with mock.patch.object(g, "WIN") as win, mock.patch.object(g, "wait_until", side_effect=wait):
                    win.owned_window_handle.return_value = 1001
                    win.owned_window_on_current_desktop.return_value = True
                    win.desktop_rgba.side_effect = desktop
                    win.foreground_pid.side_effect = foreground
                    if case == "delayed-desktop":
                        with self.assertRaisesRegex(OSError, "test ends at the first switch chord"):
                            g.overlay_shell_desktop_probe(run, "card", 101, mock.Mock())
                        run.key.assert_called_once_with("win+ctrl+d")
                        self.assertEqual(win.desktop_rgba.call_count, 2)
                        run.screen_grab.assert_called_once_with("overlay-shell.before-switch", frame=magenta)
                    elif case == "desktop-blind":
                        # A stable owned foreground with no desktop swatch is a recorded limit, not a switch.
                        g.overlay_shell_desktop_probe(run, "card", 101, mock.Mock())
                        run.key.assert_not_called()
                        run.screen_grab.assert_called_once_with("overlay-shell.before-switch", frame=dark)
                        self.assertIn("limited desktop proof", run.step.call_args.args[0])
                    else:
                        with self.assertRaises(g.ScenarioFailed) as failure:
                            g.overlay_shell_desktop_probe(run, "card", 101, mock.Mock())
                        run.key.assert_not_called()
                        if case == "no-compositor":
                            self.assertEqual(failure.exception.last["compositor_pixels"], 0)
                            win.desktop_rgba.assert_not_called()
                        else:
                            self.assertEqual(failure.exception.last["foreground_after"], 303)
                            self.assertGreater(failure.exception.last["desktop_pixels"], 0)
                            run.screen_grab.assert_called_once_with("overlay-shell.before-switch", frame=magenta)

    def test_switch_cleanup_covers_late_observations_and_reports_unknown_restoration(self) -> None:
        for case in ("no-probe", "no-switch", "late-switch", "injection-error", "unknown", "close-unverified"):
            with self.subTest(case=case):
                clock = 0.0
                run = mock.Mock()
                run.expect.return_value = {"displays": []}
                open_editor = mock.Mock(return_value=202)

                def sleep(seconds):
                    nonlocal clock
                    clock += seconds

                def wait(probe, **kwargs):
                    return wait_until(probe, **kwargs, clock=lambda: clock, sleep=sleep)

                def inject(chord):
                    if case == "injection-error" and chord == "win+ctrl+d":
                        raise OSError("input failed after the shell received the chord")

                def membership(pid, hwnd=None):
                    if pid == 202:
                        self.assertEqual(hwnd, 2002)
                        return True
                    if not run.key.called:
                        return None if case == "no-probe" else True
                    if run.key.call_args == mock.call("win+ctrl+F4"):
                        return case != "close-unverified"
                    if case == "unknown":
                        return None
                    if case in {"late-switch", "injection-error"}:
                        return clock < 3.5
                    return case != "close-unverified"

                run.key.side_effect = inject
                with mock.patch.object(g, "WIN") as win, mock.patch.object(g, "wait_until", side_effect=wait), \
                        mock.patch.object(g, "colour_pixels", return_value=5):
                    win.owned_window_handle.side_effect = {101: 1001, 202: 2002}.__getitem__
                    win.owned_window_on_current_desktop.side_effect = membership
                    win.foreground_pid.return_value = 101
                    if case in {"unknown", "close-unverified"}:
                        with self.assertRaisesRegex(g.ScenarioFailed, "verify restoration"):
                            g.overlay_shell_desktop_probe(run, "card", 101, open_editor)
                    elif case == "injection-error":
                        with self.assertRaisesRegex(OSError, "after the shell received"):
                            g.overlay_shell_desktop_probe(run, "card", 101, open_editor)
                    else:
                        g.overlay_shell_desktop_probe(run, "card", 101, open_editor)

                expected = [] if case == "no-probe" else [mock.call("win+ctrl+d")]
                if case in {"late-switch", "injection-error", "close-unverified"}:
                    expected.append(mock.call("win+ctrl+F4"))
                    open_editor.assert_called_once_with()
                else:
                    open_editor.assert_not_called()
                self.assertEqual(run.key.call_args_list, expected)
                if case in {"late-switch", "injection-error"}:
                    run.screen_grab.assert_called_once_with("overlay-shell.before-switch",
                                                            frame=win.desktop_rgba.return_value)
                    win.bring_to_front.assert_called_once_with(101)
                    self.assertTrue(all(call.args == (101, 1001) for call in
                                        win.owned_window_on_current_desktop.call_args_list if call.args[0] == 101))


class TargetTests(unittest.TestCase):
    def test_resolves_pane_centres_and_the_whole_portal(self) -> None:
        self.assertEqual(g.resolve_target(STATUS, "portal:demo/output"), (550, 270))
        self.assertEqual(g.resolve_target(STATUS, "portal:demo/header"), (400, 70))
        self.assertEqual(g.resolve_target(STATUS, "portal:demo/close"), (688, 62))
        self.assertEqual(g.resolve_target(STATUS, "portal:demo"), (400, 250))
        self.assertEqual(g.resolve_target(STATUS, "zone:notification-area/card"), (550, 70))
        self.assertEqual(g.resolve_target(STATUS, "zone:notification-area/card/0"), (475, 105))
        self.assertEqual(g.resolve_target(STATUS, "zone:notification-area/card/1"), (615, 105))
        self.assertEqual(g.resolve_target(STATUS, "zone:notification-area/card/close"), (688, 22))
        self.assertEqual(g.resolve_target(STATUS, "widget:main-status"), (170, 550))
        self.assertEqual(g.resolve_target(STATUS, "widget:main-status/hover"), (310, 516))

    def test_go_to_resolves_only_the_admin_rect_for_that_card(self) -> None:
        entry = STATUS["notifications"][0]
        rect = {"x": 600, "y": 15, "w": 46, "h": 20}
        status = {**STATUS, "notifications": [{**entry, "goto": rect}]}
        self.assertEqual(g.resolve_target(status, "zone:notification-area/card/goto"), (623, 25))
        with self.assertRaisesRegex(LookupError, "not shown"):
            g.resolve_target(STATUS, "zone:notification-area/card/goto")

    def test_hidden_or_missing_targets_raise(self) -> None:
        with self.assertRaisesRegex(LookupError, "not shown"):
            g.resolve_target(STATUS, "portal:demo/unread_badge")
        with self.assertRaisesRegex(LookupError, "not on screen"):
            g.resolve_target(STATUS, "portal:other/output")

        for target in ["zone:notification-area/missing/0", "zone:notification-area/card/2",
                       "zone:notification-area/card/-1", "zone:notification-area/card/nope", "widget:missing/hover"]:
            with self.subTest(target=target), self.assertRaises(LookupError):
                g.resolve_target(STATUS, target)
        hidden = {**STATUS, "notifications": None, "widgets": [{**STATUS["widgets"][0], "hover_target": None}]}
        for target in ["zone:notification-area/card/0", "widget:main-status/hover"]:
            with self.subTest(target=target), self.assertRaises(LookupError):
                g.resolve_target(hidden, target)

    def test_offset_primary_display_raises(self) -> None:
        moved = {**STATUS, "displays": [{"x": -1920, "y": 0}]}
        with self.assertRaisesRegex(LookupError, "origin"):
            g.resolve_target(moved, "portal:demo/output")

    def test_colour_pixels_counts_only_near_matches(self) -> None:
        magenta, grey = bytes((255, 0, 255, 255)), bytes((40, 40, 40, 255))
        frame = (4, 2, magenta * 3 + grey + bytes((250, 6, 250, 255)) + grey * 3)
        self.assertEqual(g.colour_pixels(frame, g.CAPTURE_RGB, step=1), 4)
        self.assertEqual(g.colour_pixels(frame, g.CAPTURE_RGB, tolerance=0, step=1), 3)

    def test_exclude_from_capture_is_written_into_runtime_and_restored(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            run = g.Run(Path("unused"), Path(directory))
            run.config = Path(directory) / "tze_hud.toml"
            original = '[runtime]\nprofile = "full-display"\n'
            g.set_exclude_from_capture(run, original, True)
            self.assertEqual(run.config.read_text(),
                             '[runtime]\nexclude_from_capture = true\nprofile = "full-display"\n')
            g.set_exclude_from_capture(run, original, False)
            self.assertEqual(run.config.read_text(), original)

    def test_a_failed_restore_restart_never_masks_the_scenario_failure(self) -> None:
        run = mock.Mock()
        run.config.read_text.return_value = "[runtime]\n"
        run.smoke.ok.return_value = {"surfaces": [{"s": "zone:pip"}]}
        restarts = iter([{"capture_exclusion": {"supported": True}}, RuntimeError("no replacement")])

        def restart(_run):
            outcome = next(restarts)
            if isinstance(outcome, Exception):
                raise outcome
            return outcome
        with mock.patch.object(g, "WIN") as win, mock.patch.object(g, "restart_owned", side_effect=restart), \
                mock.patch.object(g, "prove_excluded", side_effect=g.ScenarioFailed("excluded", {})), \
                mock.patch.object(g, "colour_pixels", return_value=5):
            win.desktop_rgba.return_value = (1, 1, b"\0\0\0\0")
            with self.assertRaises(g.ScenarioFailed) as failure:
                g.scenario_capture_exclusion(run)
        self.assertEqual(failure.exception.step, "excluded")
        run.step.assert_any_call("restore restart failed: RuntimeError: no replacement")

    def test_region_crops_rows_inside_a_rect(self) -> None:
        width, height = 4, 3
        rgba = bytes(range(width * height * 4))
        rows = g.region((width, height, rgba), {"x": 1, "y": 1, "w": 2, "h": 2}, inset=0)
        self.assertEqual(rows, [rgba[(1 * 4 + 1) * 4:(1 * 4 + 3) * 4], rgba[(2 * 4 + 1) * 4:(2 * 4 + 3) * 4]])


class CardHelperTests(unittest.TestCase):
    def test_busy_scene_is_neither_settled_geometry_nor_an_exit(self) -> None:
        run = g.Run(Path("unused"), Path("unused"))
        idle = {"frames_presented": 12, "idle_since_ms": 500}
        busy = dict(idle, portals=None, notifications=None, widgets=None, dock=None)
        drawn = {**idle, **STATUS}
        empty = dict(drawn, notifications=[])
        run.status = mock.Mock(side_effect=[busy, drawn, busy, drawn, empty])
        with mock.patch.object(g, "wait_until", side_effect=lambda *a, **kw: wait_until(*a, **kw, sleep=lambda _: None)):
            self.assertIs(run.settle(), drawn)
            gone = run.expect("card exited", lambda st: g.notification_entry(st, "card") is None)
        self.assertIs(gone, empty)
        self.assertEqual(run.status.call_count, 5)

    def test_publish_target_keyboard_and_acknowledged_answer_use_observed_state(self) -> None:
        for mode, scenario in [("click", g.scenario_card_click), ("keys", g.scenario_card_keyboard),
                               ("dismiss", g.scenario_card_dismiss)]:
            with self.subTest(mode=mode):
                run = g.Run(Path("unused"), Path("unused"))
                run.smoke, run.inj = mock.Mock(), mock.Mock()
                status = copy.deepcopy(STATUS)
                status["portals"][0]["s"] = "portal:gesture-card-keys"
                status["portals"][0]["focus"] = "composer"
                status["notifications"] = []
                run.status = lambda: status
                run.settle = lambda: status
                pending = []
                # The status mirror reports all four drawer controls as tile
                # focus. This fixture also has a clipped notification body.
                stops = [None] * 4 + ["body", "close", 0, 1]
                remaining = iter(stops)
                def call(verb, args, **kwargs):
                    if verb == "hud_publish":
                        card = copy.deepcopy(STATUS["notifications"][0])
                        card["key"] = args["key"]
                        card["state"] = "entering"  # valid last-frame phase even after quiescence
                        if mode == "keys":
                            card["reveal_sources"] = [{"field": "body"}]
                        status["notifications"] = [card]
                        return False, {}
                    self.assertEqual(verb, "hud_input")
                    items, pending[:] = pending[:], []
                    return False, {"items": items}
                run.smoke.call.side_effect = call
                def answer(action):
                    if status["notifications"]:
                        card = status["notifications"].pop()
                        pending.append({"id": "owned-event", "s": card["s"], "key": card["key"],
                                        "action": action(card["key"]), "kind": "dismiss" if mode == "dismiss" else "callback"})
                def click(*_):
                    if mode != "keys":
                        answer(lambda key: "dismiss" if mode == "dismiss" else key + "-first")
                def key(chord):
                    if chord == "Tab":
                        card = status["notifications"][0]
                        status["portals"][0]["focus"] = "tile"
                        stop = next(remaining)
                        if stop == "body":
                            card["reveal"] = {"field": stop}
                        else:
                            card.pop("reveal", None)
                            card["focus"] = stop
                    elif chord == "Return":
                        self.assertEqual(status["notifications"][0]["focus"], 1)
                        answer(lambda key: key + "-second")
                def move(x, y):  # the HUD shows the hand over card controls only
                    rects = [r for c in status["notifications"]
                             for r in [c["close"], *(a["rect"] for a in c["actions"])]]
                    hand = any(r["x"] <= x < r["x"] + r["w"] and r["y"] <= y < r["y"] + r["h"] for r in rects)
                    status["cursor"] = "hand" if hand else "arrow"
                run.inj.click.side_effect, run.inj.key.side_effect = click, key
                run.inj.move_abs.side_effect = move
                with mock.patch.object(g, "open_portal"):
                    scenario(run)
                publish = run.smoke.call.call_args_list[0]
                self.assertEqual(publish.args[0], "hud_publish")
                self.assertEqual(publish.args[1]["surface"], "zone:notification-area")
                self.assertEqual(publish.args[1]["content"]["actions"][1]["label"], "Second")
                self.assertTrue(run.publications)
                run.smoke.ok.assert_called_once_with("hud_input", {"ack": ["owned-event"]})
                self.assertFalse(status["notifications"])
                self.assertFalse(pending)
                run.inj.move_abs.assert_called()
                if mode == "keys":
                    self.assertEqual(run.inj.key.call_args_list, [mock.call("Tab")] * len(stops) + [mock.call("Return")])
                else:
                    self.assertEqual(run.inj.move_abs.call_args.args, (688, 22) if mode == "dismiss" else (475, 105))
        # A failed wait keeps the actual observation for scenario diagnostics.
        run = g.Run(Path("unused"), Path("unused"))
        run.status = lambda: STATUS
        with self.assertRaises(g.ScenarioFailed) as failure:
            run.expect("missing card", lambda s: g.notification_entry(s, "absent") is not None, timeout_s=0)
        self.assertEqual(failure.exception.last["notifications"], STATUS["notifications"])
        self.assertEqual(failure.exception.step, "missing card")



class SafeModeWitnessTests(unittest.TestCase):
    """hud-zvu0j: the 65 s pause witness and its failure cleanup."""

    # At this exact instant observe_for accepts (now >= paused + 65) while
    # `now - paused` rounds to 64.99999999999994.
    PAUSED, BOUNDARY = 478.39226673274817, 543.3922667327481

    def _run(self, safe_mode: dict) -> mock.Mock:
        run = mock.Mock()
        run.status.side_effect = lambda: {"safe_mode": safe_mode["on"]}

        def key(chord):
            self.assertEqual(chord, "ctrl+shift+F12")
            safe_mode["on"] = not safe_mode["on"]

        run.key.side_effect = key
        run.smoke.call.return_value = (True, {"code": "SAFE_MODE_ACTIVE"})
        return run

    def _scenario(self, run: mock.Mock, ended: float) -> None:
        clock = iter([self.PAUSED, ended])
        with mock.patch.object(g, "open_portal"), \
                mock.patch.object(g.time, "monotonic", side_effect=lambda: next(clock)):
            g.scenario_safe_mode(run)

    def test_the_float_boundary_instant_counts_as_the_full_65_seconds(self) -> None:
        self.assertLess(self.BOUNDARY - self.PAUSED, 65)
        self.assertGreaterEqual(self.BOUNDARY, self.PAUSED + 65.0)
        safe_mode = {"on": False}
        run = self._run(safe_mode)
        self._scenario(run, self.BOUNDARY)
        self.assertEqual(run.key.call_count, 2, "pause, then the scenario's own resume")
        self.assertFalse(safe_mode["on"])

    def test_an_early_return_still_fails_and_releases_safe_mode(self) -> None:
        safe_mode = {"on": False}
        run = self._run(safe_mode)
        with self.assertRaises(g.ScenarioFailed) as failure:
            self._scenario(run, self.PAUSED + 64.9)
        self.assertEqual(failure.exception.args[0], "pause observation spans the normal reap deadline")
        self.assertFalse(safe_mode["on"], "the failed witness released its own pause")
        self.assertEqual(run.key.call_count, 2)

    def test_a_failed_witness_cannot_poison_the_next_scenario(self) -> None:
        safe_mode = {"on": False}
        run = self._run(safe_mode)
        run.out = Path("unused")
        run.clear_publications.return_value = []
        run.observe_for.side_effect = g.ScenarioFailed("portal reaped while paused", {})
        seen = []
        restart = mock.Mock(__doc__="restart", side_effect=lambda _run: seen.append(safe_mode["on"]))
        with mock.patch.dict(g.SCENARIOS, {"safe-mode": g.scenario_safe_mode, "restart": restart}, clear=True), \
                mock.patch.object(g, "open_portal"), contextlib.redirect_stdout(io.StringIO()):
            results = g.run_scenarios(run, ["safe-mode", "restart"])
        self.assertEqual([r["outcome"] for r in results], ["FAIL", "PASS"])
        self.assertEqual(results[0]["step"], "portal reaped while paused", "the original failure reports")
        self.assertEqual(seen, [False])

    def test_a_failure_before_the_measured_pause_also_releases_it(self) -> None:
        safe_mode = {"on": False}
        run = self._run(safe_mode)
        run.smoke.call.return_value = (False, {"ok": True})  # publish wrongly accepted while paused
        with mock.patch.object(g, "open_portal"), self.assertRaises(g.ScenarioFailed) as failure:
            g.scenario_safe_mode(run)
        self.assertEqual(failure.exception.args[0], "publishing while paused returns SAFE_MODE_ACTIVE")
        self.assertFalse(safe_mode["on"])
        run.observe_for.assert_not_called()


class SmokeErrorTests(unittest.TestCase):
    def test_a_refused_tool_names_its_code_and_hint(self) -> None:
        smoke = g.Smoke("http://127.0.0.1:5555/mcp", "psk")
        refusal = {"code": "INTERNAL", "hint": "input state busy; retry hud_input"}
        with mock.patch.object(smoke, "call", return_value=(True, refusal)), \
                self.assertRaisesRegex(AssertionError, "hud_input: tool error response "
                                       "INTERNAL: input state busy; retry hud_input"):
            smoke.ok("hud_input", {"ack": ["a1"]})


class ReplyLatencyPollTests(unittest.TestCase):
    """REQ-pending-input-011: percentile math, summary formatting, and scenario registration."""

    def test_nearest_rank_percentile_ms(self) -> None:
        self.assertEqual(g.percentile_ms([42.0], 50), 42.0)
        self.assertEqual(g.percentile_ms([42.0], 95), 42.0)
        samples = [100.0, 10.0, 50.0, 20.0, 90.0, 30.0, 80.0, 40.0, 70.0, 60.0]
        # Nearest-rank for n=10: p50 -> index 4 (50.0), p95 -> index 9 (100.0).
        self.assertEqual(g.percentile_ms(samples, 50), 50.0)
        self.assertEqual(g.percentile_ms(samples, 95), 100.0)
        # Nearest-rank for n=20: p95 -> ceil(19) - 1 = 18 (19th value).
        twenty = [float(i) for i in range(1, 21)]
        self.assertEqual(g.percentile_ms(twenty, 50), 10.0)
        self.assertEqual(g.percentile_ms(twenty, 95), 19.0)
        for bad_samples, bad_p in (([], 50), ([1.0], 0), ([1.0], 101)):
            with self.assertRaises(ValueError):
                g.percentile_ms(bad_samples, bad_p)

    def test_reply_latency_payload_and_summary_line(self) -> None:
        portal = [10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0]
        card = [15.0, 25.0, 35.0, 45.0, 55.0]
        payload, line = g.reply_latency_payload("xtest", portal, card)
        self.assertEqual(payload["injector"], "xtest")
        self.assertEqual(payload["portal_poll"]["n"], 10)
        self.assertEqual(payload["portal_poll"]["p50_ms"], 50.0)
        self.assertEqual(payload["portal_poll"]["p95_ms"], 100.0)
        self.assertEqual(payload["portal_poll"]["max_ms"], 100.0)
        self.assertEqual(payload["card_publish_poll"]["n"], 5)
        self.assertEqual(payload["card_publish_poll"]["p50_ms"], 35.0)
        self.assertEqual(payload["card_publish_poll"]["p95_ms"], 55.0)
        self.assertEqual(payload["combined"]["n"], 15)
        self.assertEqual(payload["combined"]["p50_ms"], 45.0)
        self.assertEqual(payload["combined"]["p95_ms"], 100.0)
        self.assertEqual(
            line,
            "reply-latency-poll: portal_poll n=10 p50=50.0ms p95=100.0ms max=100.0ms"
            " | card_publish_poll n=5 p50=35.0ms p95=55.0ms max=55.0ms"
            " | combined n=15 p50=45.0ms p95=100.0ms max=100.0ms",
        )
        self.assertIn("reply-latency-poll", g.SCENARIOS)
        self.assertNotIn("reply-latency-poll", g.TIER_W_ONLY)
        self.assertNotIn("reply-latency-poll", g.OVERLAY_SCENARIOS)

    def test_scenario_reply_latency_poll_uses_perf_counter_for_both_paths(self) -> None:
        for zero_delta in (False, True):
            with self.subTest(zero_delta=zero_delta), tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp)
                run = mock.MagicMock()
                run.injector = "sendinput"
                run.out = out
                run.timeline = []
                run.smoke.url = "http://127.0.0.1:1/mcp"
                run.psk = "test-psk"

                perf_now = 100.0
                portal_idx = 0
                card_idx = 0
                acked: list[str] = []
                pending_card = False

                def advance(dt: float) -> None:
                    nonlocal perf_now
                    if not zero_delta:
                        perf_now += dt

                def key(name: str) -> None:
                    self.assertEqual(name, "Return")
                    advance(0.0025)

                def click() -> None:
                    nonlocal pending_card
                    pending_card = True
                    advance(0.004)

                run.inj.key.side_effect = key
                run.inj.click.side_effect = click

                session = mock.MagicMock()

                def session_ok(tool: str, args: dict, **_kwargs: object) -> dict:
                    nonlocal portal_idx, card_idx, pending_card
                    if tool == "hud_publish":
                        if args.get("key") == "step":
                            return {"ok": True, "pending_input": 1 if pending_card else 0}
                        return {"ok": True}
                    if tool == "hud_input":
                        if "ack" in args:
                            acked.extend(args["ack"])
                            pending_card = False
                            return {"ok": True}
                        if "wait_ms" in args:
                            idx = portal_idx
                            portal_idx += 1
                            return {"items": [{"id": f"p-{idx:02d}", "text": f"poll-reply-{idx:02d}"}]}
                        idx = card_idx
                        card_idx += 1
                        return {
                            "items": [{
                                "id": f"c-{idx:02d}",
                                "key": f"latency-card-{idx:02d}",
                                "action": f"latency-pick-{idx:02d}",
                            }]
                        }
                    raise AssertionError(f"unexpected tool call: {tool}")

                session.ok.side_effect = session_ok

                with (
                    mock.patch.object(g, "SessionSmoke", return_value=session),
                    mock.patch.object(g.time, "monotonic", return_value=100.0),
                    mock.patch.object(g.time, "perf_counter", side_effect=lambda: perf_now),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    if zero_delta:
                        with self.assertRaisesRegex(g.ScenarioFailed, "portal_poll sample 0 latency bounds"):
                            g.scenario_reply_latency_poll(run)
                    else:
                        g.scenario_reply_latency_poll(run)
                session.end.assert_called_once_with()
                if not zero_delta:
                    self.assertEqual(
                        acked,
                        [f"p-{i:02d}" for i in range(10)] + [f"c-{i:02d}" for i in range(5)],
                    )
                    artifact = json.loads((out / "reply-latency-poll.json").read_text(encoding="utf-8"))
                    self.assertEqual(artifact["injector"], "sendinput")
                    self.assertEqual(artifact["portal_poll"]["n"], 10)
                    self.assertEqual(artifact["card_publish_poll"]["n"], 5)
                    self.assertEqual(artifact["combined"]["n"], 15)
                    self.assertTrue(all(ms == 2.5 for ms in artifact["portal_poll"]["samples_ms"]))
                    self.assertTrue(all(ms == 4.0 for ms in artifact["card_publish_poll"]["samples_ms"]))


class CardReplyScenarioTests(unittest.TestCase):
    """hud-ljhku.18: scenario_card_reply verifies 1->4 row wrap growth, stationary button, cap, and submit."""

    def test_card_reply_checks_growth_cap_and_submit(self) -> None:
        heights = [32.0, 72.0, 92.0]
        typed: list[str] = []
        stage = {"idx": 0}

        def status_for(h: float) -> dict:
            return {
                "notifications": [{
                    "s": "zone:notification-area",
                    "key": "gesture-card-reply",
                    "actions": [{"rect": {"x": 10.0, "y": 100.0, "w": 80.0, "h": 30.0}}],
                    "reply_field": {"x": 10.0, "y": 138.0, "w": 320.0, "h": h},
                }]
            }

        run = mock.MagicMock()
        run.type.side_effect = lambda s: (typed.append(s), stage.__setitem__("idx", min(2, stage["idx"] + (1 if len(typed) >= 2 else 0))))
        run.inputs.return_value = []
        run.expect.side_effect = lambda _name, pred: (
            status_for(heights[stage["idx"]])
            if pred(status_for(heights[stage["idx"]]))
            else (_ for _ in ()).throw(g.ScenarioFailed(_name, {}))
        )
        with mock.patch.object(g, "open_card"), mock.patch.object(g, "take_card_answer") as take:
            g.scenario_card_reply(run)
        self.assertEqual(len(typed), 3)
        take.assert_called_once_with(run, "gesture-card-reply", "use-database", reply_text="".join(typed))
        run.key.assert_called_once_with("Return")


class ReplyLatencyPushTests(unittest.TestCase):
    """hud-ywji8.8 Slice 3: push latency summary formatting and Tier-L-only registration."""

    def test_reply_push_latency_payload_and_registration(self) -> None:
        portal = [10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0]
        card = [15.0, 25.0, 35.0, 45.0, 55.0]
        hook_empty = [7.0, 8.0, 9.0]
        hook_pending = [7.5, 8.5]
        payload, line = g.reply_push_latency_payload("xtest", portal, card, hook_empty, hook_pending)
        self.assertEqual(payload["injector"], "xtest")
        self.assertEqual(payload["portal_push"]["p50_ms"], 50.0)
        self.assertEqual(payload["portal_push"]["p95_ms"], 100.0)
        self.assertEqual(payload["card_push"]["p50_ms"], 35.0)
        self.assertEqual(payload["combined"]["n"], 15)
        self.assertEqual(payload["hook_empty"]["max_ms"], 9.0)
        self.assertEqual(payload["hook_pending"]["p95_ms"], 8.5)
        self.assertTrue(line.startswith("reply-latency-push: portal_push n=10"))
        self.assertIn("reply-latency-push", g.SCENARIOS)
        self.assertIn("reply-latency-push", g.TIER_L_ONLY)
        self.assertNotIn("reply-latency-push", g.TIER_W_ONLY)
        with mock.patch.object(g, "WINDOWS", True), contextlib.redirect_stderr(io.StringIO()), \
                self.assertRaises(SystemExit) as failure:
            g.main(["--exe", "unused.exe", "--injector", "sendinput", "reply-latency-push"])
        self.assertEqual(failure.exception.code, 2)


class TenSessionLoadTests(unittest.TestCase):
    """hud-ywji8.9: pure verification helpers and Tier-L registration for ten-session-load."""

    def test_no_portal_covers_live_card(self) -> None:
        card = {"s": "zone:notification-area", "key": "k1", "state": "shown", "display": 0,
                "rect": {"x": 968, "y": 52, "w": 291, "h": 110}}
        # Adjacent and partially overlapping portals on display 0 pass.
        for portal_rect in ({"x": 0, "y": 0, "w": 960, "h": 600}, {"x": 240, "y": 0, "w": 850, "h": 600}):
            g.check_no_portal_covers_live_card({
                "portals": [{"s": "portal:a", "display": 0, "rect": portal_rect}],
                "notifications": [card],
            })
        # Different display or exiting card passes when require_nonempty=False.
        g.check_no_portal_covers_live_card({
            "portals": [{"s": "portal:a", "display": 1, "rect": {"x": 0, "y": 0, "w": 1280, "h": 800}}],
            "notifications": [card],
        }, require_nonempty=False)
        g.check_no_portal_covers_live_card({
            "portals": [{"s": "portal:a", "display": 0, "rect": {"x": 0, "y": 0, "w": 1280, "h": 800}}],
            "notifications": [{**card, "state": "exiting"}],
        }, require_nonempty=False)
        # Full containment, malformed/non-positive rects, and empty surfaces fail closed.
        for label, status, pattern in (
            ("full cover", {"portals": [{"s": "portal:a", "display": 0, "rect": {"x": 0, "y": 0, "w": 1280, "h": 800}}],
                            "notifications": [card]}, "fully covers"),
            ("bad portal rect", {"portals": [{"s": "portal:a", "display": 0, "rect": {"x": 0, "y": 0, "w": 0, "h": 400}}],
                                 "notifications": [card]}, "malformed or non-positive portal rect"),
            ("bad card rect", {"portals": [{"s": "portal:a", "display": 0, "rect": {"x": 0, "y": 0, "w": 900, "h": 400}}],
                               "notifications": [{**card, "rect": None}]}, "malformed or non-positive live card rect"),
            ("empty portals", {"portals": [], "notifications": [card]}, "expected visible portal"),
            ("empty live cards", {"portals": [{"s": "portal:a", "display": 0, "rect": {"x": 0, "y": 0, "w": 900, "h": 400}}],
                                  "notifications": [{**card, "state": "exiting"}]}, "expected visible portal"),
        ):
            with self.subTest(case=label), self.assertRaisesRegex(g.ScenarioFailed, pattern):
                g.check_no_portal_covers_live_card(status)

    def test_unanswered_cards_accounted(self) -> None:
        base_status = {
            "notifications": [
                {"s": "zone:notification-area", "key": "c8", "state": "shown"},
                {"s": "zone:notification-area", "key": "c9", "state": "shown"},
            ],
            "holdings": {
                "state": "complete",
                "omitted_records": 0,
                "agents": [{"id": "gesture", "surfaces": [{"surface": "zone:notification-area", "count": 5}]}],
            },
            "dock": {
                "roster": {
                    "rows": [
                        {"session": f"load-0{i}", "marks": ["waiting"] if i >= 5 else []}
                        for i in range(10)
                    ]
                }
            },
        }
        summary = g.check_unanswered_cards_accounted(
            base_status,
            live_expected_keys={"c5", "c6", "c7", "c8", "c9"},
            displaced_keys={"c0", "c1", "c2", "c3", "c4"},
            answered_keys=set(),
            live_waiting_labels={f"load-0{i}" for i in range(5, 10)},
            non_waiting_labels={f"load-0{i}" for i in range(5)},
        )
        self.assertEqual(summary["drawn"], ["c8", "c9"])
        self.assertEqual(summary["retained_undrawn"], 3)
        self.assertEqual(summary["held_count"], 5)

        # Zero drawn cards when live unanswered cards exist fails closed.
        none_drawn = copy.deepcopy(base_status)
        none_drawn["notifications"] = []
        with self.assertRaisesRegex(g.ScenarioFailed, "zero live notification cards drawn"):
            g.check_unanswered_cards_accounted(
                none_drawn, live_expected_keys={"c5", "c6", "c7", "c8", "c9"},
                displaced_keys={"c0", "c1", "c2", "c3", "c4"}, answered_keys=set(),
            )
        # Silently dropped card (holdings count < expected) fails.
        dropped = copy.deepcopy(base_status)
        dropped["holdings"]["agents"][0]["surfaces"][0]["count"] = 4
        with self.assertRaisesRegex(g.ScenarioFailed, "accounted in holdings"):
            g.check_unanswered_cards_accounted(
                dropped, live_expected_keys={"c5", "c6", "c7", "c8", "c9"},
                displaced_keys={"c0", "c1", "c2", "c3", "c4"}, answered_keys=set(),
            )
        # Incomplete holdings diagnostic fails closed.
        partial = copy.deepcopy(base_status)
        partial["holdings"]["state"] = "partial"
        with self.assertRaisesRegex(g.ScenarioFailed, "holdings diagnostic incomplete"):
            g.check_unanswered_cards_accounted(
                partial, live_expected_keys={"c5", "c6", "c7", "c8", "c9"},
                displaced_keys={"c0", "c1", "c2", "c3", "c4"}, answered_keys=set(),
            )
        # Missing dock.roster fails closed when waiting labels are requested.
        no_roster = copy.deepcopy(base_status)
        no_roster["dock"] = {"rows": 10}
        with self.assertRaisesRegex(g.ScenarioFailed, "dock.roster.rows missing"):
            g.check_unanswered_cards_accounted(
                no_roster, live_expected_keys={"c5", "c6", "c7", "c8", "c9"},
                displaced_keys={"c0", "c1", "c2", "c3", "c4"}, answered_keys=set(),
                live_waiting_labels={f"load-0{i}" for i in range(5, 10)},
            )
        # Missing expected session row in dock.roster.rows fails closed.
        missing_row = copy.deepcopy(base_status)
        missing_row["dock"]["roster"]["rows"].pop(0)
        with self.assertRaisesRegex(g.ScenarioFailed, "missing from dock.roster"):
            g.check_unanswered_cards_accounted(
                missing_row, live_expected_keys={"c5", "c6", "c7", "c8", "c9"},
                displaced_keys={"c0", "c1", "c2", "c3", "c4"}, answered_keys=set(),
                live_waiting_labels={f"load-0{i}" for i in range(5, 10)},
                non_waiting_labels={f"load-0{i}" for i in range(5)},
            )
        # Missing waiting mark on an unanswered session fails.
        missing_wait = copy.deepcopy(base_status)
        missing_wait["dock"]["roster"]["rows"][7]["marks"] = []
        with self.assertRaisesRegex(g.ScenarioFailed, "waiting mark"):
            g.check_unanswered_cards_accounted(
                missing_wait, live_expected_keys={"c5", "c6", "c7", "c8", "c9"},
                displaced_keys={"c0", "c1", "c2", "c3", "c4"}, answered_keys=set(),
                live_waiting_labels={f"load-0{i}" for i in range(5, 10)},
            )

    def test_session_input_isolation(self) -> None:
        # Mixed None (displaced) + str (portal) on load-00 verifies None-safe sorting.
        expected = {
            "load-00": [("displaced", "k0", None), ("portal", "portal:g-load-00", "hi-0")],
            "load-01": [("portal", "portal:g-load-01", "hi-1")],
            "load-02": [("card", "k2", "cb-2")],
            "load-03": [],
        }
        received = {
            "load-00": [
                {"s": "portal:g-load-00", "text": "hi-0"},
                {"s": "zone:notification-area", "key": "k0", "kind": "displaced"},
            ],
            "load-01": [{"s": "portal:g-load-01", "text": "hi-1"}],
            "load-02": [{"s": "zone:notification-area", "key": "k2", "action": "cb-2"}],
            "load-03": [],
        }
        g.check_session_input_isolation(received, expected)
        # Cross-delivery into untouched session must fail.
        leaked = copy.deepcopy(received)
        leaked["load-03"].append({"s": "portal:g-load-01", "text": "hi-1"})
        with self.assertRaisesRegex(g.ScenarioFailed, "isolation violated"):
            g.check_session_input_isolation(leaked, expected)
        # Swapped ownership must fail.
        swapped = copy.deepcopy(received)
        swapped["load-02"], swapped["load-03"] = swapped["load-03"], swapped["load-02"]
        with self.assertRaisesRegex(g.ScenarioFailed, "isolation violated"):
            g.check_session_input_isolation(swapped, expected)
        # Displaced item on a wrong surface must fail.
        wrong_surface = copy.deepcopy(received)
        wrong_surface["load-00"][1]["s"] = "zone:other"
        with self.assertRaisesRegex(g.ScenarioFailed, "isolation violated"):
            g.check_session_input_isolation(wrong_surface, expected)

    def test_ten_session_cost_and_tier_l_registration(self) -> None:
        def sample(mono_us, cpu_us, main_w, comp_w, presents, *, gpu_sub=None, surf_acq=None, pid=4242):
            return {
                "pid": pid,
                "cost": {
                    "sample_monotonic_us": mono_us,
                    "cpu_us": cpu_us,
                    "working_set_bytes": 120 * 1024 * 1024,
                    "private_bytes": 90 * 1024 * 1024,
                    "threads": 12,
                    "wakeups": {
                        "main": main_w, "compositor": comp_w,
                        "raw_mouse": 0, "excluded_os": 0, "excluded_sampler": 0,
                    },
                    "presents": {"total": presents, "by_display": {"PRIMARY": presents}},
                    "gpu_submissions": presents if gpu_sub is None else gpu_sub,
                    "surface_acquisitions": presents if surf_acq is None else surf_acq,
                },
            }

        s0 = sample(10_000_000, 1_000_000, 100, 50, 200)
        s1 = sample(12_500_000, 1_050_000, 102, 50, 200)
        report = g.check_ten_session_cost(s0, s1, session_count=10)
        self.assertEqual(report["presents_total"], 0)
        self.assertEqual(report["combined_wakeups"], 2)
        self.assertAlmostEqual(report["cpu_pct"], 2.0, places=2)
        self.assertEqual(report["ceilings"]["presents_total"], 0)
        self.assertEqual(report["ceilings"]["gpu_submissions"], 0)
        self.assertEqual(report["ceilings"]["surface_acquisitions"], 0)
        self.assertAlmostEqual(report["ceilings"]["combined_wakeups_per_s"], 7.0, places=2)

        for label, bad_s0, bad_s1, pattern in (
            ("non-dict payload", None, s1, "invalid cost_only payload type"),
            ("missing pid", sample(10_000_000, 1_000_000, 100, 50, 200, pid=None), s1, "PID"),
            ("bool pid", sample(10_000_000, 1_000_000, 100, 50, 200, pid=True),
             sample(12_500_000, 1_050_000, 102, 50, 200, pid=True), "PID"),
            ("pid changed", s0, sample(12_500_000, 1_050_000, 102, 50, 200, pid=9999), "PID"),
            ("missing cpu_us", s0, sample(12_500_000, None, 102, 50, 200), "cpu_us"),
            ("bool counter", sample(10_000_000, 1_000_000, True, 50, 200), s1, "non-negative int"),
            ("negative counter", sample(10_000_000, 1_000_000, -1, 50, 200), s1, "non-negative int"),
            ("backwards wakeup", s0, sample(12_500_000, 1_050_000, 99, 50, 200), "moved backwards"),
            ("presents exceeded", s0, sample(12_500_000, 1_050_000, 100, 50, 201), "presents 1 > ceiling 0"),
            ("gpu_submissions exceeded", s0, sample(12_500_000, 1_050_000, 100, 50, 200, gpu_sub=201), "gpu_submissions 1 > ceiling 0"),
            ("surface_acquisitions exceeded", s0, sample(12_500_000, 1_050_000, 100, 50, 200, surf_acq=201), "surface_acquisitions 1 > ceiling 0"),
            ("wakeups exceeded", s0, sample(12_500_000, 1_050_000, 130, 50, 200), "wakeups/s"),
            ("cpu exceeded", s0, sample(12_500_000, 1_500_000, 100, 50, 200), "cpu_pct"),
        ):
            with self.subTest(case=label), self.assertRaisesRegex(g.ScenarioFailed, pattern):
                g.check_ten_session_cost(bad_s0, bad_s1, session_count=10)

        self.assertIn("ten-session-load", g.SCENARIOS)
        self.assertIn("ten-session-load", g.TIER_L_ONLY)
        self.assertNotIn("ten-session-load", g.TIER_W_ONLY)
        with mock.patch.object(g, "WINDOWS", True), contextlib.redirect_stderr(io.StringIO()), \
                self.assertRaises(SystemExit) as failure:
            g.main(["--exe", "unused.exe", "--injector", "sendinput", "ten-session-load"])
        self.assertEqual(failure.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
