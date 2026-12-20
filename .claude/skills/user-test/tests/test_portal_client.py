"""Unit tests for the hud-projection portal client (no network)."""

from contextlib import ExitStack, contextmanager, suppress
import importlib.util
import errno
import http.server
import inspect
import json
import os
import select
import shutil
import signal
import socket
import struct
from pathlib import Path
import subprocess
import sys
import threading
import time
import uuid
from unittest import mock

import pytest

ROOT = Path(__file__).resolve().parents[4]
SPEC = importlib.util.spec_from_file_location(
    "portal_client", ROOT / ".claude/skills/hud-projection/scripts/portal_client.py"
)
client = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(client)


def tool_response(value, is_error=False):
    result = {"content": [{"type": "text", "text": json.dumps(value)}]}
    if is_error:
        result["isError"] = True
    return {"jsonrpc": "2.0", "id": 1, "result": result}


class FakeServer:
    def __init__(self, replies):
        self.calls = []
        self.replies = list(replies)

    def __call__(self, method, params, request_id=1):
        self.calls.append((method, params))
        return self.replies.pop(0)


def run(argv, replies):
    server = FakeServer(replies)
    with mock.patch.object(client, "rpc", server):
        client.main(argv)
    return server.calls


def test_publish_attaches_through_hud_publish(capsys):
    calls = run(
        ["publish", "--id", "s1", "--text", "hi", "--expects-reply", "--state", "active", "--ttl-ms", "0"],
        [tool_response({"ok": True})],
    )
    assert calls == [
        (
            "tools/call",
            {
                "name": "hud_publish",
                "arguments": {
                    "surface": "portal:s1",
                    "content": "hi",
                    "expects_reply": True,
                    "status": "active",
                    "ttl_ms": 0,
                },
            },
        )
    ]
    assert json.loads(capsys.readouterr().out) == {"ok": True}
    calls = run(["publish", "--id", "s1"], [tool_response({"ok": True})])
    assert calls[0][1]["arguments"] == {"surface": "portal:s1"}
    capsys.readouterr()
    with mock.patch.object(client, "rpc", return_value=tool_response({"ok": True})) as rpc:
        assert client.call_tool("hud_publish", {"surface": "portal:s1"}, timeout=0.35) == {"ok": True}
        rpc.assert_called_once_with("tools/call", {"name": "hud_publish", "arguments": {"surface": "portal:s1"}}, timeout=0.35)
    response = mock.MagicMock()
    response.__enter__.return_value.read.return_value = json.dumps(tool_response({"ok": True})).encode()
    with mock.patch.object(client, "endpoint", return_value=("http://127.0.0.1/mcp", "synthetic-pair")), mock.patch.object(client.urllib.request, "urlopen", return_value=response) as http:
        client.rpc("tools/call", {})
        assert http.call_args.kwargs["timeout"] == 60
        client.rpc("tools/call", {}, timeout=0.35)
        assert http.call_args.kwargs["timeout"] == 0.35
        with mock.patch.object(client, "session", return_value=None), mock.patch.dict(os.environ, {"CLAUDE_PROJECT_DIR": "/dev/butlers"}):
            client.call_tool("hud_publish", {"surface": "portal:s1"})
            assert json.loads(http.call_args.args[0].data)["params"] == {
                "name": "hud_publish", "arguments": {"surface": "portal:s1"},
                "_meta": {"tze-hud/project": "butlers"},
            }

    import hud_mcp
    response.__enter__.return_value.read.return_value = json.dumps(tool_response({"ok": True})).encode()
    with mock.patch.object(hud_mcp.urllib.request, "urlopen", return_value=response) as http:
        assert hud_mcp.call_tool("http://127.0.0.1/mcp", "synthetic", "hud_clear", {}, 1) == {"result": {"ok": True}}
        assert http.call_args.kwargs["timeout"] == 65
        response.__enter__.return_value.read.assert_called_with()
        hud_mcp.call_tool("http://127.0.0.1/mcp", "synthetic", "hud_clear", {}, 1, timeout=0.2, response_limit=4096)
        assert http.call_args.kwargs["timeout"] == 0.2
        response.__enter__.return_value.read.assert_called_with(4097)
        with pytest.raises(ValueError):
            hud_mcp.call_tool("http://127.0.0.1/mcp", "synthetic", "hud_clear", {}, 1, response_limit=4)


def test_poll_prints_ndjson_and_acks_on_next_call(capsys):
    item = {"id": "i1", "s": "portal:s1", "text": "yes"}
    calls = run(
        ["poll", "--wait-ms", "10", "--ack"],
        [tool_response({"items": [item], "remaining": 0}), tool_response({"items": [], "remaining": 0})],
    )
    assert [c[1]["name"] for c in calls] == ["hud_input", "hud_input"]
    assert calls[1][1]["arguments"] == {"ack": ["i1"]}
    assert json.loads(capsys.readouterr().out.strip()) == item


def test_poll_accepts_the_55_second_wait_within_its_http_timeout():
    server = FakeServer([tool_response({"items": [], "remaining": 0})])
    with mock.patch.object(client, "rpc", server), pytest.raises(SystemExit):
        client.main(["poll", "--wait-ms", "55000"])
    assert server.calls[0][1]["arguments"]["wait_ms"] == 55000
    timeout = inspect.signature(client.rpc).parameters["timeout"].default
    assert timeout > 55  # A full wait plus its reply fits one HTTP request.


def test_poll_with_ack_stops_at_first_reply(capsys):
    """A background waiter (--rounds N --ack) must exit on the first reply."""
    item = {"id": "i1", "s": "portal:s1", "text": "yes"}
    calls = run(
        ["poll", "--wait-ms", "10", "--rounds", "5", "--ack"],
        [
            tool_response({"items": [], "remaining": 0}),
            tool_response({"items": [item], "remaining": 0}),
            tool_response({"items": [], "remaining": 0}),
        ],
    )
    assert [c[1]["arguments"] for c in calls] == [
        {"wait_ms": 10, "max_items": calls[0][1]["arguments"]["max_items"]},
        {"wait_ms": 10, "max_items": calls[0][1]["arguments"]["max_items"]},
        {"ack": ["i1"]},
    ]
    assert json.loads(capsys.readouterr().out.strip()) == item


def test_poll_without_input_exits_3():
    with pytest.raises(SystemExit) as exit_info:
        run(["poll", "--wait-ms", "10"], [tool_response({"items": [], "remaining": 0})])
    assert exit_info.value.code == 3


def test_tool_error_prints_code_and_hint(capsys):
    with pytest.raises(SystemExit) as exit_info:
        run(
            ["clear", "--id", "s1"],
            [tool_response({"code": "NOT_HELD", "hint": "hud_publish first"}, is_error=True)],
        )
    assert exit_info.value.code == 1
    assert json.loads(capsys.readouterr().out) == {"code": "NOT_HELD", "hint": "hud_publish first"}


def test_hold_calls_hud_hold_with_portal_surface():
    calls = run(["hold", "--id", "s1", "--ttl-ms", "600000"], [tool_response({"ok": True})])
    assert calls == [
        (
            "tools/call",
            {"name": "hud_hold", "arguments": {"surface": "portal:s1", "ttl_ms": 600000}},
        )
    ]


USAGE = ROOT / ".claude/skills/hud-projection/scripts/hud_usage.py"
HANG_GUARD = 5


def usage_probe():
    """Child-only standard-library instrumentation. Run the real helper entry point."""
    import fcntl
    import http.client
    import runpy
    import signal
    import socket
    import sys
    import time
    import urllib.request
    from types import SimpleNamespace

    script, descriptor, mode = sys.argv[1:]
    sys.argv = [script]
    main = runpy.run_path(script)["main"]
    with socket.socket(fileno=int(descriptor)) as channel:
        if mode in ("budget", "persistence"):
            now = 40.0

            def locking(event, args):
                nonlocal now
                if event == "fcntl.flock":
                    now = max(now, 40.125)
                    if args[1] == fcntl.LOCK_EX:
                        channel.send(b"persist")

            sys.addaudithook(locking)

        if mode == "trickle":
            # The server sends each next byte only after the real client has
            # consumed the last one. The process alarm remains unmodified.
            reading_body = False

            def progress(frame, event, value):
                nonlocal reading_body
                if event == "call" and frame.f_code is http.client.HTTPResponse.read.__code__:
                    reading_body = True
                    channel.send(b"read")
                if (reading_body and event == "return" and value == 1
                        and frame.f_code is socket.SocketIO.readinto.__code__):
                    channel.send(b"byte")

            sys.setprofile(progress)
        elif mode == "budget":
            # Waiting for peer processes and a writer must not spend the
            # held owner's delivery budget in either scheduling scenario.
            clock = SimpleNamespace(**vars(time))
            clock.monotonic = lambda: now
            alarms = SimpleNamespace(**vars(signal))

            def arm(which, seconds, interval=0):
                assert which == signal.ITIMER_REAL and interval == 0
                assert signal.getsignal(signal.SIGALRM) == signal.SIG_DFL
                channel.send(f"alarm {float(seconds)}".encode())

            open_request = urllib.request.urlopen

            def observed_request(request, *, timeout):
                nonlocal now
                channel.send(f"send {timeout}".encode())
                # The timeout above is in virtual seconds. Use only a hang
                # guard for the real socket while the test controls the ACK.
                response = open_request(request, timeout=15)
                now = 40.75
                return response

            alarms.setitimer = arm
            main.__globals__.update(time=clock, signal=alarms)
            urllib.request.urlopen = observed_request
        main()


class LoopbackToolHarness:
    """Fake tool endpoint and lifecycle helpers for the usage subprocess tests."""

    def __init__(self, home):
        self.home = home
        home.mkdir()
        self.private_cwd = str(home.resolve())
        self.worker_script = SPEC.origin
        self.records = []
        self.committed = []
        self.hold_before_commit = False
        self.drop_ack = False
        self.tool_reply = None
        self.ack_sent = threading.Event()
        self.block_clear = False
        self.release = threading.Event()
        self.received = threading.Event()
        self.block_text = None
        self.fail_text = None
        self.fail_remaining = 0
        self.trickle = False
        self.next_byte = threading.Event()
        self.guard = threading.Condition()
        harness = self

        class Server(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                with harness.guard:
                    harness.records.append(request)
                arguments = request["params"]["arguments"]
                content = arguments.get("content", arguments.get("params", {}).get("readout"))
                held = ((harness.block_text is not None and content == harness.block_text)
                        or (harness.block_clear and request["params"]["name"] == "hud_clear"))
                if not (harness.hold_before_commit and held):
                    harness.commit(request)
                if held:
                    harness.received.set()
                    harness.release.wait()
                if harness.hold_before_commit and held:
                    harness.commit(request)
                if harness.drop_ack:
                    self.close_connection = True
                    return
                if content == harness.fail_text and harness.fail_remaining:
                    harness.fail_remaining -= 1
                    self.send_response(503)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                response = json.dumps(harness.tool_reply or tool_response({"ok": True})).encode()
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                try:
                    if harness.trickle:
                        harness.received.set()
                        for byte in response[:2]:
                            harness.next_byte.wait()
                            harness.next_byte.clear()
                            if harness.release.is_set():
                                break
                            self.wfile.write(bytes([byte]))
                            self.wfile.flush()
                        harness.release.wait()
                    else:
                        self.wfile.write(response)
                        self.wfile.flush()
                        harness.ack_sent.set()
                except (BrokenPipeError, ConnectionResetError):
                    pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Server)
        self.server.daemon_threads = True
        # Avoid paying the default half-second shutdown poll for every case.
        self.thread = threading.Thread(target=lambda: self.server.serve_forever(poll_interval=0.01), daemon=True)
        self.thread.start()
        self.env = os.environ.copy()
        self.env.update(HOME=str(home), HUD_HOST=f"127.0.0.1:{self.server.server_port}")
        paired = home / ".config/tze-hud"
        paired.mkdir(parents=True)
        psk = paired / "127.0.0.1.psk"
        psk.write_text("synthetic-hook-pair-not-a-real-secret")
        psk.chmod(0o600)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.release.set()
        self.next_byte.set()
        self.wait_idle()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(2)
        assert not self.thread.is_alive()

    def owns(self, entry):
        # Check the private cwd before inspecting a worker command line.
        try:
            return (os.readlink(entry / "cwd") == self.private_cwd and
                    str(self.worker_script).encode() in (entry / "cmdline").read_bytes().split(b"\0"))
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            return False

    def wait_idle(self):
        deadline = time.monotonic() + HANG_GUARD
        # A supervisor can spawn one last worker before exiting. Rescan only
        # after an observed exit and use the same cleanup budget throughout.
        while True:
            owned = next((p for p in Path("/proc").iterdir() if p.name.isdigit() and self.owns(p)), None)
            if owned is None:
                return
            try:
                fd = os.pidfd_open(int(owned.name))
            except ProcessLookupError:
                continue
            try:
                if self.owns(owned):  # The PID might have changed hands before pinning.
                    assert select.select([fd], [], [], max(0, deadline - time.monotonic()))[0], (
                        f"owned hook worker {owned.name} did not terminate")
            finally:
                os.close(fd)

    def commit(self, request):
        with self.guard:
            self.committed.append(request)
            self.guard.notify_all()

    def wait_for_commits(self, count):
        with self.guard:
            assert self.guard.wait_for(lambda: len(self.committed) == count, timeout=HANG_GUARD)

    def publications(self):
        return [r["params"]["arguments"] for r in self.records if r["params"]["name"] == "hud_publish"]


class UsageHarness(LoopbackToolHarness):
    """Official-docs-derived SYNTHETIC statusline JSON, not owner recordings."""

    def __init__(self, home):
        super().__init__(home)
        self.server.daemon_threads = False  # server_close also awaits owned HTTP handlers.
        # Adopt this fixture's detached children so cancellation tests can
        # collect actual exit status instead of leaving orphans to PID 1.
        import ctypes
        self.libc = ctypes.CDLL(None, use_errno=True)
        previous = ctypes.c_int()
        assert self.libc.prctl(37, ctypes.byref(previous), 0, 0, 0) == 0
        self.previous_subreaper = previous.value
        assert self.libc.prctl(36, 1, 0, 0, 0) == 0
        (home / ".config/tze-hud").chmod(0o700)
        self.env["TZ"] = "UTC"
        self.env.pop("HUD_USAGE_WIDGET", None)
        self.reset = int(time.time()) + 3600
        self.process_results = []
        self.owned_children = []
        self.registration_listener = None
        self.worker_script = USAGE
        self.workers = set()

    def track_wrapper_children(self):
        # Each shim connects before exec. Only the parent can release the
        # helper, and it does so *after* observing the existing stdout.
        address = "\0hud-usage-test-" + uuid.uuid4().hex
        listener = self.registration_listener = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        listener.bind(address)
        listener.listen()
        listener.settimeout(HANG_GUARD)
        commands = self.home / "bin"
        commands.mkdir()
        setsid = shutil.which("setsid", path=self.env["PATH"])
        assert setsid
        for name, role, action in (
            ("setsid", b"h", f"os.execv({setsid!r}, [{setsid!r}, *sys.argv[1:]])"),
            ("await-cancel", b"s", "signal.pause()"),
        ):
            shim = commands / name
            shim.write_text(f"#!{sys.executable}\nimport os, signal, socket, sys\n"
                            f"with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as channel:\n"
                            f"    channel.connect({address!r})\n"
                            f"    channel.sendall({role!r})\n"
                            "    assert channel.recv(1) == b'+'\n"
                            f"{action}\n")
            shim.chmod(0o755)
        self.env["PATH"] = str(commands) + os.pathsep + self.env["PATH"]

    def wrapper(self, script, payload, *, cancel=False, acknowledge=False):
        expected = "\033[32mexisting Ω\033[0m\n".encode()
        roles = {b"h", b"s"} if cancel else {b"h"}
        with ExitStack() as stack:
            parent = stack.enter_context(subprocess.Popen(
                ["bash", str(script)], cwd=self.home, env=self.env, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
            ))
            try:
                parent.stdin.write(json.dumps(payload).encode())
                parent.stdin.close()
                parent.stdin = None
                peers = {}
                while roles:
                    peer = stack.enter_context(self.registration_listener.accept()[0])
                    peer.settimeout(HANG_GUARD)
                    pid, uid, _ = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                    assert uid == os.getuid() and os.readlink(f"/proc/{pid}/cwd") == self.private_cwd
                    role = peer.recv(1)
                    assert role in roles and os.getpgid(pid) == parent.pid and pid != parent.pid
                    roles.remove(role)
                    descriptor = os.pidfd_open(pid)
                    self.owned_children.append((pid, descriptor, role))
                    peers[role] = (pid, descriptor, peer)

                helper, descriptor, channel = peers[b"h"]
                for stream in (1, 2):
                    assert os.path.samefile(f"/proc/{helper}/fd/{stream}", os.devnull)
                if cancel:
                    peers[b"s"][2].sendall(b"+")
                    assert select.select([parent.stdout], [], [], HANG_GUARD)[0]
                    assert os.read(parent.stdout.fileno(), 4096) == expected
                    assert parent.poll() is None
                else:
                    # Both pipes must close while the helper is still at its
                    # barrier, even if this input will trigger a helper fault.
                    assert parent.communicate(timeout=HANG_GUARD) == (expected, b"")
                    assert parent.returncode == 0
                assert not select.select([descriptor], [], [], 0)[0]
                channel.sendall(b"+")
                if cancel:
                    assert self.received.wait(HANG_GUARD)
                    assert os.getsid(helper) == helper
                    os.killpg(parent.pid, signal.SIGTERM)
                    assert parent.communicate(timeout=HANG_GUARD) == (b"", b"")
                    assert parent.returncode == -signal.SIGTERM
                    if acknowledge:
                        self.release.set()
                self.reap_detached()
                return next(r["returncode"] for r in reversed(self.process_results)
                            if r.get("detached_pid") == helper)
            finally:
                if parent.poll() is None:
                    with suppress(ProcessLookupError):
                        os.killpg(parent.pid, signal.SIGKILL)

    def __exit__(self, *args):
        try:
            for process in self.workers:
                if process.poll() is None:
                    process.kill()
                process.communicate(timeout=HANG_GUARD)
            super().__exit__(*args)
        finally:
            try:
                self.reap_detached()
            finally:
                try:
                    # Also close HTTP when its completion assertion failed;
                    # subreaper restoration must not depend on a PASS.
                    self.release.set()
                    self.next_byte.set()
                    self.server.shutdown()
                    self.server.server_close()
                    self.thread.join(2)
                    if self.registration_listener is not None:
                        self.registration_listener.close()
                    # Failure cleanup touches only the pinned fixture children.
                    cleanup_errors = []
                    for pid, descriptor, _ in self.owned_children:
                        try:
                            if not select.select([descriptor], [], [], 0)[0]:
                                try:
                                    signal.pidfd_send_signal(descriptor, signal.SIGKILL)
                                except ProcessLookupError:
                                    pass  # It exited after the live check.
                            try:
                                os.waitid(os.P_PIDFD, descriptor, os.WEXITED)
                            except ChildProcessError:
                                pass
                        except Exception as error:
                            cleanup_errors.append(error)
                        finally:
                            try:
                                os.close(descriptor)
                            except OSError as error:
                                cleanup_errors.append(error)
                    if cleanup_errors:
                        raise ExceptionGroup("owned fixture child cleanup failed", cleanup_errors)
                finally:
                    assert self.libc.prctl(36, self.previous_subreaper, 0, 0, 0) == 0
                    receipt_root = os.environ.get("TZE_HUD_USAGE_TEST_RECEIPTS")
                    if receipt_root:
                        receipt = Path(receipt_root) / (self.home.name + ".json")
                        receipt.parent.mkdir(parents=True, exist_ok=True)
                        receipt.write_text(json.dumps({"provenance": "docs-derived synthetic loopback fixture",
                                                       "requests": self.records, "committed": self.committed,
                                                       "processes": self.process_results}, indent=2))

    def wait_idle(self):
        self.reap_detached()
        super().wait_idle()

    def reap_detached(self):
        for pid, descriptor, role in list(self.owned_children):
            assert select.select([descriptor], [], [], HANG_GUARD)[0], (
                f"owned fixture child {pid} remained live after fixture wait")
            try:
                status = os.waitid(os.P_PIDFD, descriptor, os.WEXITED)
            except ChildProcessError:
                # Bash can reap its foreground child during cancellation.
                assert role == b"s", f"detached helper {pid} lost its owned exit status"
                self.process_results.append({"owned_pid": pid, "reaped_by_wrapper": True})
            else:
                assert status.si_pid == pid
                returncode = status.si_status if status.si_code == os.CLD_EXITED else -status.si_status
                self.process_results.append({"detached_pid": pid, "role": role.decode(),
                                             "returncode": returncode})
            self.owned_children.remove((pid, descriptor, role))
            os.close(descriptor)

    def payload(self, pct=41.2, reset=None):
        return {"rate_limits": {"five_hour": {"used_percentage": pct, "resets_at": reset or self.reset}},
                "context_window": {"used_percentage": 99}, "private_unknown": "discard-this-synthetic-text"}

    @contextmanager
    def observed(self, payload, mode):
        reader, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with reader, child:
            reader.settimeout(HANG_GUARD)
            fd = child.fileno()
            probe = inspect.getsource(usage_probe) + "\nusage_probe()"
            process = self.launch(payload, command=[sys.executable, "-c", probe, str(USAGE), str(fd), mode],
                                  pass_fds=(fd,))
            child.close()
            yield process, reader

    def launch(self, payload, *, command=None, pass_fds=()):
        raw = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        p = subprocess.Popen(command or [sys.executable, str(USAGE)], cwd=self.home, env=self.env,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             pass_fds=pass_fds)
        self.workers.add(p)
        p.stdin.write(raw)
        p.stdin.close()
        p.stdin = None
        return p

    def finish(self, process, expected=0):
        out, err = process.communicate(timeout=HANG_GUARD)
        self.workers.remove(process)
        self.process_results.append({"returncode": process.returncode,
                                     "stdout_bytes": len(out), "stderr_bytes": len(err)})
        assert out == err == b""
        assert process.returncode == expected

    def replay(self, payload):
        self.finish(self.launch(payload))

    def state_path(self):
        paths = list((self.home / ".cache/tze-hud/claude-usage").glob("*/state.json"))
        assert len(paths) == 1
        return paths[0]

    def state(self):
        path = self.state_path()
        assert path.stat().st_size <= 2048
        assert path.stat().st_mode & 0o077 == 0
        raw = path.read_text()
        assert "discard-this" not in raw and "synthetic-hook-pair" not in raw
        return json.loads(raw)


def test_usage_metric_steps_new_window_and_unavailable(tmp_path):
    with UsageHarness(tmp_path / "usage") as h:
        h.replay(h.payload())
        first = h.publications()[0]
        assert first["params"]["level"] == pytest.approx(0.412)
        assert first == {"surface": "widget:usage", "params": {
            "level": first["params"]["level"], "label": "5h usage", "severity": "info",
            "readout": f'41% · resets {time.strftime("%H:%M", time.gmtime(h.reset))}'}}
        h.replay(h.payload(41.9))
        assert len(h.records) == 1
        h.replay(h.payload(42))
        h.replay(h.payload(42))
        h.replay(h.payload(79.9))
        h.replay(h.payload(80))
        assert [r["params"]["arguments"]["params"]["severity"] for r in h.records] == ["info"] * 3 + ["warning"]
        h.replay(h.payload(80, h.reset + 3600))
        assert len(h.records) == 5
        # Every unavailable spelling clears once, including pre-first-response,
        # noneligible accounts, malformed metrics, and unrelated-only windows.
        unavailable = [{}, {"rate_limits": {}}, {"rate_limits": {"five_hour": None}},
                       {"rate_limits": {"seven_day": {"used_percentage": 20}}},
                       h.payload(10, time.time() - 1), b"{", b"[]"]
        unavailable += [h.payload(v) for v in (None, "42", True, -1, 101, float("nan"), float("inf"))]
        unavailable += [{"rate_limits": {"five_hour": {"used_percentage": 20, "resets_at": v}}}
                        for v in (None, "9999999999", True, float("nan"), 1e100)]
        for value in unavailable:
            h.replay(value)
        assert len(h.records) == 6
        assert h.records[-1]["params"] == {"name": "hud_clear", "arguments": {"surface": "widget:usage"}}
        assert h.state()["ack"]["key"] == [0, -1]
        h.env["HUD_USAGE_WIDGET"] = "other-usage"
        h.replay(h.payload(0))
        h.replay(h.payload(100))
        assert h.publications()[-1]["surface"] == "widget:other-usage"
        assert h.publications()[-1]["params"]["level"] == 1
        h.tool_reply = tool_response({"code": "NOT_HELD"}, is_error=True)
        h.replay({})
        assert h.records[-1]["params"]["name"] == "hud_clear"
        count = len(h.records)
        h.replay({})
        assert len(h.records) == count


def test_usage_concurrent_claim_and_obsolete_ack_preserve_desire(tmp_path):
    import fcntl
    with UsageHarness(tmp_path / "concurrent") as h:
        h.block_text = f'41% · resets {time.strftime("%H:%M", time.gmtime(h.reset))}'
        with h.observed(h.payload(), "budget") as (first, events):
            assert events.recv(64) == b"alarm 1.0"
            assert events.recv(64) == b"send 0.875"
            assert h.received.wait(HANG_GUARD)
            others = [h.launch(h.payload()) for _ in range(5)]
            for process in others:
                h.finish(process)
            h.replay(h.payload(42))
            h.replay(h.payload(43))
            # The held owner keeps the delivery lock, but real writers can
            # still record a newer generation without sending anything.
            assert len(h.records) == 1
            assert h.state()["desired"]["pct"] == 43
            with open(h.state_path().parent / "state.lock", "r+") as locked:
                fcntl.flock(locked, fcntl.LOCK_EX)
                h.release.set()
                assert h.ack_sent.wait(HANG_GUARD)
                # The actual blocking flock after parsing this ACK, while
                # this writer still holds state.lock. No timed liveness guess.
                assert events.recv(64) == b"persist"
                assert first.poll() is None and len(h.records) == 1
            assert events.recv(64) == b"send 0.25"
            assert events.recv(64) == b"persist"
            assert events.recv(64) == b"alarm 0.0"
            h.finish(first)
            assert events.recv(64) == b""
        assert [r["params"]["arguments"]["params"]["readout"].split("%")[0] for r in h.records] == ["41", "43"]
        assert h.state()["desired"]["pct"] == 43 and h.state()["ack"] == {"generation": h.state()["generation"], "key": [h.reset, 43]}
        h.replay(h.payload(43.9))
        assert len(h.records) == 2
        h.replay(h.payload(44))
        assert len(h.records) == 3  # A distinct genuine transition gets its own attempt.

        # Waiting for local ACK persistence shares the original process budget;
        # an unresponsive local lock must not turn into an unbounded wait/send.
        h.block_text = f'45% · resets {time.strftime("%H:%M", time.gmtime(h.reset))}'
        h.received.clear()
        h.release.clear()
        h.ack_sent.clear()
        with h.observed(h.payload(45), "persistence") as (blocked, events):
            assert h.received.wait(HANG_GUARD)
            with open(h.state_path().parent / "state.lock", "r+") as locked:
                fcntl.flock(locked, fcntl.LOCK_EX)
                h.release.set()
                assert h.ack_sent.wait(HANG_GUARD)
                assert events.recv(64) == b"persist"
                h.finish(blocked, -signal.SIGALRM)
        assert len(h.records) == 4
        assert h.state()["ack"]["key"] == [h.reset, 44]
        assert h.state()["attempted"] == {"generation": h.state()["generation"], "key": [h.reset, 45]}
        h.replay(h.payload(45))
        assert len(h.records) == 4  # Parsed but unpersisted success remains uncertain.

        h.block_text = f'46% · resets {time.strftime("%H:%M", time.gmtime(h.reset))}'
        h.release.clear()
        h.received.clear()
        with h.observed(h.payload(46), "budget") as (pending, events):
            assert events.recv(64) == b"alarm 1.0"
            assert events.recv(64) == b"send 0.875"
            assert h.received.wait(HANG_GUARD)
            h.replay(h.payload(47))
            admitted = h.state()["generation"]
            assert len(h.records) == 5 and h.state()["desired"]["pct"] == 47
            # Deliver the recorded alarm only after the new generation exists.
            # The blocked ACK above exercises actual kernel timer expiry.
            pending.send_signal(signal.SIGALRM)
            h.finish(pending, -signal.SIGALRM)
        h.replay(h.payload(47))  # Same observation claims the distinct pending generation.
        assert len(h.records) == 6
        assert h.state()["ack"] == {"generation": admitted, "key": [h.reset, 47]}
        h.release.set()

        h.drop_ack = True
        h.replay({})
        assert h.state()["ack"]["generation"] == admitted
        h.drop_ack = False
        h.replay(h.payload(47))  # Historical ACK equality cannot suppress a new transition.
        assert len(h.records) == 8
        assert h.state()["ack"] == {"generation": admitted + 2, "key": [h.reset, 47]}


@pytest.mark.parametrize("failure", ["ack-loss", "late-commit", "crash", "trickle", "oversized-ack"])
def test_usage_uncertain_generation_allows_distinct_transition(tmp_path, failure):
    with UsageHarness(tmp_path / failure) as h:
        if failure == "ack-loss":
            h.drop_ack = True
        elif failure == "trickle":
            h.trickle = True
        elif failure == "oversized-ack":
            h.tool_reply = tool_response({"ok": True, "padding": "x" * 5000})
        else:
            h.block_text = f'41% · resets {time.strftime("%H:%M", time.gmtime(h.reset))}'
            h.hold_before_commit = True
        if failure == "trickle":
            with h.observed(h.payload(), "trickle") as (p, events):
                assert h.received.wait(HANG_GUARD) and h.committed == h.records
                assert events.recv(64) == b"read"
                for _ in range(2):
                    h.next_byte.set()
                    assert events.recv(64) == b"byte"
                # The HTTP response has made progress twice but remains
                # incomplete. The original alarm still terminates this process.
                h.finish(p, -signal.SIGALRM)
                h.release.set()
        else:
            p = h.launch(h.payload())
            if failure in ("late-commit", "crash"):
                assert h.received.wait(HANG_GUARD) and not h.committed
                if failure == "crash":
                    p.kill()
                h.finish(p, -signal.SIGKILL if failure == "crash" else -signal.SIGALRM)
                assert not h.committed
            else:
                h.finish(p)
        uncertain = h.state()
        h.drop_ack = h.trickle = False
        h.tool_reply = None
        h.replay(h.payload(41.9))
        h.replay(h.payload())  # Another real process cannot retry this generation.
        assert len(h.records) == 1 and h.state() == uncertain
        for payload in (h.payload(42), {}):
            h.replay(payload)
            h.replay(payload)
        assert [r["params"]["name"] for r in h.records] == ["hud_publish", "hud_publish", "hud_clear"]
        assert uncertain["attempted"] == {"generation": uncertain["generation"], "key": [h.reset, 41]}
        assert uncertain["ack"] is None
        assert h.records[1]["params"]["arguments"]["params"]["level"] == 0.42
        local = h.state()
        assert local["ack"] == {"generation": local["generation"], "key": [0, -1]}
        h.release.set()
        h.wait_for_commits(3)
        if failure in ("late-commit", "crash"):
            # Production helper requests 41,42,clear; the old server mutation
            # survives its client and resurrects 41 after acknowledged clear.
            assert h.committed == [h.records[1], h.records[2], h.records[0]]
        h.replay({})
        assert len(h.records) == 3 and h.state() == local  # No same-generation repair.
        h.replay(h.payload(1, h.reset + 3600))
        h.replay(h.payload(1.9, h.reset + 3600))
        assert len(h.records) == 4
        assert h.state()["ack"]["key"] == [h.reset + 3600, 1]

        if failure == "late-commit":
            # The same unfenced seam also lets an old clear remove an ACKed
            # new window at the same whole percentage. Release is not a fence.
            h.block_clear = True
            h.release.clear()
            h.received.clear()
            old_clear = h.launch({})
            assert h.received.wait(HANG_GUARD)
            h.finish(old_clear, -signal.SIGALRM)
            h.block_clear = False
            h.replay(h.payload(1, h.reset + 7200))
            newer = h.state()
            assert newer["ack"] == {"generation": newer["generation"], "key": [h.reset + 7200, 1]}
            assert h.committed[-1] == h.records[-1]
            h.release.set()
            h.wait_for_commits(len(h.records))
            assert h.committed[-2:] == [h.records[-1], h.records[-2]]
            assert h.committed[-1]["params"]["name"] == "hud_clear"
            h.replay(h.payload(1, h.reset + 7200))
            assert len(h.records) == 6 and h.state() == newer
            h.replay(h.payload(2, h.reset + 7200))
            assert len(h.records) == 7


def test_usage_wrapper_stdout_and_detached_cancellation(tmp_path):
    with UsageHarness(tmp_path / "wrapper") as h:
        h.track_wrapper_children()
        h.block_text = f'41% · resets {time.strftime("%H:%M", time.gmtime(h.reset))}'
        script = h.home / "statusline.sh"
        # This is the documented one-line addition. Existing stdout is emitted
        # before deliberately holding the statusline parent for cancellation.
        addition = f'(setsid "{sys.executable}" "{USAGE}" <<<"$input" >/dev/null 2>&1 & ) 2>/dev/null'
        wrapper = '#!/bin/bash\ninput=$(cat)\n' + addition + '\nprintf "\\033[32mexisting Ω\\033[0m\\n"\n'
        script.write_text(wrapper + "await-cancel\n")
        assert h.wrapper(script, h.payload(), cancel=True, acknowledge=True) == 0
        assert h.state()["ack"]["key"] == [h.reset, 41]
        # Another caller's live child is not part of this fixture's completion.
        unrelated = subprocess.Popen(
            [sys.executable, "-c", "import sys; print('ready', flush=True); sys.stdin.buffer.read()"],
            cwd=tmp_path, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        assert unrelated.stdout.readline() == b"ready\n"
        h.process_results.append({"unrelated_probe_pid": unrelated.pid, "state": "live"})
        try:
            h.reap_detached()
            assert unrelated.poll() is None, "fixture must not wait for or reap another caller's child"
        finally:
            assert unrelated.communicate(timeout=1) == (b"", b"")
            assert unrelated.returncode == 0
            h.process_results.append({"unrelated_probe_pid": unrelated.pid, "returncode": unrelated.returncode})

        h.hold_before_commit = True
        h.block_text = f'42% · resets {time.strftime("%H:%M", time.gmtime(h.reset))}'
        h.received.clear()
        h.release.clear()
        # Without a response the detached helper still survives cancellation
        # and expires by its own alarm, leaving this generation uncertain.
        assert h.wrapper(script, h.payload(42), cancel=True) == -signal.SIGALRM
        assert len(h.records) == 2 and len(h.committed) == 1
        before = len(h.records)
        h.replay(h.payload(42))
        assert len(h.records) == before
        h.replay(h.payload(43))
        assert len(h.records) == before + 1 and h.state()["ack"]["key"] == [h.reset, 43]
        h.release.set()
        # Each actual wrapper must return its existing output immediately even
        # when the detached helper cannot publish. No shell wait is installed.
        script.write_text(wrapper)
        state_path = h.state_path()
        key = h.home / ".config/tze-hud/127.0.0.1.psk"
        for failure in ("invalid-widget", "missing-pair", "unsafe-state", "lock", "down"):
            if failure == "invalid-widget":
                h.env["HUD_USAGE_WIDGET"] = "../invalid"
            elif failure == "missing-pair":
                key.rename(key.with_suffix(".saved"))
            elif failure == "unsafe-state":
                state_path.chmod(0o644)
            elif failure == "down":
                h.server.shutdown()
                h.server.server_close()
            import fcntl
            with open(state_path.parent / "state.lock", "r+") as locked:
                if failure == "lock":
                    fcntl.flock(locked, fcntl.LOCK_EX)
                before = len(h.records)
                assert h.wrapper(script, h.payload(42)) == 0
                assert len(h.records) == before
                h.process_results.append({"wrapper_failure": failure, "helper_after_stdout": True})
            h.env.pop("HUD_USAGE_WIDGET", None)
            if failure == "missing-pair":
                key.with_suffix(".saved").rename(key)
            state_path.chmod(0o600)

    # Exercise actual __exit__ fallback: an owned process can finish between
    # the readiness check and signal. Its disappearance must not skip the next
    # owned child or replace the completion failure that initiated cleanup.
    children, descriptors, gone, statuses = [], [], [], []
    completion_failure = AssertionError("controlled owned completion failure")
    real_select, real_signal, real_waitid = select.select, signal.pidfd_send_signal, os.waitid

    def exit_after_live_check(readers, writers, errors, timeout):
        result = real_select(readers, writers, errors, timeout)
        if readers == descriptors[:1] and not result[0] and children[0].poll() is None:
            assert children[0].communicate(timeout=1) == (b"", b"")
            assert children[0].returncode == 0
        return result

    def observe_signal(descriptor, sig):
        try:
            return real_signal(descriptor, sig)
        except ProcessLookupError as error:
            gone.append((descriptor, error.errno))
            cleanup.process_results.append({"cleanup_race_pid": children[0].pid, "signal_errno": error.errno})
            raise

    def observe_status(kind, descriptor, options):
        status = real_waitid(kind, descriptor, options)
        statuses.append(status)
        if status.si_pid == children[1].pid:
            children[1].returncode = status.si_status if status.si_code == os.CLD_EXITED else -status.si_status
            cleanup.process_results.append({"cleanup_remaining_pid": status.si_pid,
                                            "returncode": children[1].returncode})
        return status

    try:
        with mock.patch.object(UsageHarness, "reap_detached", side_effect=completion_failure), \
                mock.patch.object(select, "select", side_effect=exit_after_live_check), \
                mock.patch.object(signal, "pidfd_send_signal", side_effect=observe_signal), \
                mock.patch.object(os, "waitid", side_effect=observe_status):
            with pytest.raises(AssertionError) as caught:
                with UsageHarness(tmp_path / "cleanup-race") as cleanup:
                    for _ in range(2):
                        child = subprocess.Popen(
                            [sys.executable, "-c", "import sys; print('ready', flush=True); sys.stdin.buffer.read()"],
                            cwd=cleanup.home, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                        children.append(child)
                        assert child.stdout.readline() == b"ready\n"
                        descriptor = os.pidfd_open(child.pid)
                        descriptors.append(descriptor)
                        cleanup.owned_children.append((child.pid, descriptor, b"h"))
            assert caught.value is completion_failure
        assert gone == [(descriptors[0], errno.ESRCH)]
        assert [(status.si_pid, status.si_code, status.si_status) for status in statuses] == [
            (children[1].pid, os.CLD_KILLED, signal.SIGKILL)]
        for descriptor in descriptors:
            with pytest.raises(OSError) as closed:
                os.fstat(descriptor)
            assert closed.value.errno == errno.EBADF
    finally:
        # A failing old-fixture RED must also leave no probe children/FDs.
        for child in children:
            if child.poll() is None:
                child.kill()
            child.communicate(timeout=1)
        for descriptor in descriptors:
            try:
                os.close(descriptor)
            except OSError as error:
                assert error.errno == errno.EBADF


def test_usage_failures_are_silent_private_bounded_and_event_driven(tmp_path):
    import fcntl
    with UsageHarness(tmp_path / "imports") as h:
        # Exercise real application imports under the original process timer.
        # A timeout before transport must leave the same input eligible later.
        imports = h.home / "imports"
        imports.mkdir()
        marker = imports / "entered"
        original_pythonpath = h.env.get("PYTHONPATH")
        for index, module in enumerate(("hud_env", "hud_mcp")):
            marker.unlink(missing_ok=True)
            (imports / "sitecustomize.py").write_text(
                "import signal, sys\n"
                "class SlowImport:\n"
                "    def find_spec(self, fullname, path=None, target=None):\n"
                f"        if fullname == {module!r}:\n"
                f"            with open({str(marker)!r}, 'w') as out:\n"
                "                out.write(fullname)\n"
                "            signal.pause()\n"
                "sys.meta_path.insert(0, SlowImport())\n")
            h.env["PYTHONPATH"] = str(imports) + (
                os.pathsep + original_pythonpath if original_pythonpath else "")
            payload = h.payload(41 + index)
            process = h.launch(payload)
            try:
                h.finish(process, expected=-signal.SIGALRM)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.communicate(timeout=2)
                if original_pythonpath is None:
                    h.env.pop("PYTHONPATH")
                else:
                    h.env["PYTHONPATH"] = original_pythonpath
            assert marker.read_text() == module
            assert len(h.records) == index
            h.replay(payload)
            assert len(h.records) == index + 1
            assert h.state()["ack"]["key"] == [h.reset, 41 + index]
    with UsageHarness(tmp_path / "failures") as h:
        h.env["HUD_USAGE_WIDGET"] = "../unsafe"
        h.replay(h.payload())
        assert not h.records
        h.env.pop("HUD_USAGE_WIDGET")
        key = h.home / ".config/tze-hud/127.0.0.1.psk"
        key.rename(key.with_suffix(".saved"))
        h.replay(h.payload())
        assert not h.records
        key.with_suffix(".saved").rename(key)
        h.replay(b"x" * 65537)
        assert not h.records
        h.replay(h.payload())
        path = h.state_path()
        for lock_name in ("state.lock", "delivery.lock"):
            with open(path.parent / lock_name, "r+") as locked:
                fcntl.flock(locked, fcntl.LOCK_EX)
                h.replay(h.payload(42))
                # The child exited normally before this lock was released.
                # Delivery contention admits desire while state contention cannot.
                state = h.state()
                assert state["desired"]["pct"] == (41 if lock_name == "state.lock" else 42)
                assert state["ack"] == state["attempted"] == {"generation": 1, "key": [h.reset, 41]}
        assert len(h.records) == 1
        # A crash may interrupt staging before rename. Its one bounded private
        # inode is reused; repeated input must not accumulate orphan files.
        pending = path.parent / "state.pending"
        pending.write_text('{"interrupted":')
        pending.chmod(0o600)
        h.replay(h.payload(42))  # A real later invocation handles saved desire.
        assert len(h.records) == 2
        assert not pending.exists()
        assert {p.name for p in path.parent.iterdir()} == {"state.json", "state.lock", "delivery.lock"}
        inode = (path.parent / "state.lock").stat().st_ino
        for pct in range(43, 63):
            h.replay(h.payload(pct))
        assert h.state()["generation"] == 22
        assert set(h.state()) == {"version", "generation", "desired", "ack", "attempted"}
        assert (path.parent / "state.lock").stat().st_ino == inode
        assert {p.name for p in path.parent.iterdir()} == {"state.json", "state.lock", "delivery.lock"}
        count = len(h.records)
        # Version-1 state is a real externally persisted compatibility boundary.
        # Preserve a matching old inflight claim instead of migrating into retry.
        old = {"version": 1, "generation": 30, "desired": {"window": h.reset, "pct": 63, "level": 0.63},
               "ack": [h.reset, 62], "inflight": [h.reset, 63]}
        path.write_text(json.dumps(old))
        h.replay(h.payload(63))
        assert len(h.records) == count and json.loads(path.read_text()) == old
        h.replay(h.payload(62))  # A real return to the old ACK value is distinct.
        assert len(h.records) == count + 1
        assert h.state()["ack"] == {"generation": 31, "key": [h.reset, 62]}
        old["desired"] = {"window": h.reset, "pct": 64, "level": 0.64}
        path.write_text(json.dumps(old))
        h.replay(h.payload(64))  # A different pending desire already existed in old metadata.
        assert len(h.records) == count + 2
        exhausted = h.state()
        exhausted["generation"] = 2**53 - 1
        path.write_text(json.dumps(exhausted))
        h.replay(h.payload(65))
        assert json.loads(path.read_text()) == exhausted
        count = len(h.records)
        for raw in ("{}", "x" * 2049):
            path.write_text(raw)
            h.replay(h.payload(43))
        path.chmod(0o644)
        h.replay(h.payload(43))
        path.unlink()
        target = h.home / "untouched"
        target.write_text("private synthetic fixture")
        path.symlink_to(target)
        h.replay(h.payload(43))
        assert target.read_text() == "private synthetic fixture"
        assert len(h.records) == count
    # A genuine pre-send pairing failure did not poison a claim (above).
    # Connection refusal is conservatively uncertain; no repeated attempts.
    with UsageHarness(tmp_path / "down") as h:
        h.server.shutdown()
        h.server.server_close()
        h.replay(h.payload())
        assert h.state()["attempted"]["key"] == [h.reset, 41]
        attempted = h.state()["attempted"]
        h.replay(h.payload())
        assert h.state()["attempted"] == attempted
        h.replay(h.payload(42))
        assert h.state()["attempted"]["generation"] > attempted["generation"]
        assert not h.records


def test_waiter_lease_creates_0600_sends_unacked_once_and_cleans_up(tmp_path, monkeypatch, capsys):
    home = tmp_path / "home"
    sessions = home / ".config" / "tze-hud" / "sessions"
    sessions.mkdir(parents=True)
    sessions.chmod(0o700)
    monkeypatch.setenv("HOME", str(home))
    owner = 424242
    record_path = sessions / f"{owner}.json"
    record_path.write_text(json.dumps({
        "schema": 1, "host": "127.0.0.1", "url": "http://127.0.0.1:9090/mcp",
        "session": "s-1", "adapter": os.getpid(), "unacked": ["u1", "u2"],
    }))
    record_path.chmod(0o600)
    lease_path = sessions / f"{owner}.waiter"
    observed = {}

    def fake_rpc(method, params, request_id=1):
        observed.setdefault("calls", []).append(params["arguments"])
        if len(observed["calls"]) == 1:
            assert lease_path.exists()
            assert lease_path.stat().st_mode & 0o777 == 0o600
            assert lease_path.read_text().strip() == str(os.getpid())
            return tool_response({"items": [], "remaining": 0})
        return tool_response({"items": [{"id": "i9", "s": "portal:p", "text": "hi"}], "remaining": 0})

    waits = []
    monkeypatch.setattr(client.time, "sleep", waits.append)
    with mock.patch.object(client, "session", return_value={"host": "127.0.0.1", "url": "http://127.0.0.1:9090/mcp", "session": "s-1", "owner": owner}), \
            mock.patch.object(client, "rpc", fake_rpc):
        client.main(["poll", "--wait-ms", "10", "--rounds", "2"])
    assert waits == [0.07]
    assert not lease_path.exists()
    assert observed["calls"] == [
        {"wait_ms": 10, "max_items": 4, "ack": ["u1", "u2"]},
        {"wait_ms": 10, "max_items": 4},
    ]
    assert json.loads(capsys.readouterr().out.strip())["id"] == "i9"


@pytest.mark.parametrize("confirmed_at, expected", [(0.049, ["pending"]), (0.050, [])])
def test_waiter_handoff_observes_only_timely_confirmations(tmp_path, monkeypatch, confirmed_at, expected):
    from hud_mcp_stdio import Adapter, ReplyLane

    # Drive exactly the interval between the real lease creation and record
    # read. Scheduling a second interpreter inside 50 ms cannot prove this.
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.delenv("TZE_HUD_ROSTER_REPLY", raising=False)
    adapter = Adapter.__new__(Adapter)
    adapter.owner, adapter.session, adapter.proof = os.getpid(), "test-session", None
    adapter.endpoint = {"host": "127.0.0.1", "url": "http://127.0.0.1:9090/mcp"}
    adapter.tasks, adapter.stop = [], False
    adapter.replies = lane = ReplyLane(adapter)
    lane.turn_active = True
    lane.cache = [{"id": "pending", "s": "portal:main", "text": "ship"}]
    adapter.sync_session_record()
    packet, expires = lane.query(0, roster=False)
    assert expires == 0.050

    def handoff(seconds):
        assert seconds > expires and lane.paused(0.049)
        lane.confirm(packet.partition(b"\n")[0].decode(), confirmed_at)

    monkeypatch.setattr(client.time, "sleep", handoff)
    joined = dict(adapter.endpoint, owner=adapter.owner, session=adapter.session)
    with client.waiter_lease(joined) as ack:
        assert ack == expected


@pytest.mark.parametrize("change", [
    {"session": "next-scope"}, {"url": "http://127.0.0.1:9091/mcp"}, {"host": "other.example"},
])
def test_waiter_never_acks_a_replacement_record(tmp_path, monkeypatch, change):
    monkeypatch.setenv("HOME", str(tmp_path))
    owner = os.getpid()
    endpoint = {"host": "127.0.0.1", "url": "http://127.0.0.1:9090/mcp"}
    joined = dict(endpoint, owner=owner, session="first-scope")
    client.hud_env.write_session(owner, endpoint, joined["session"], ["original-id"])

    def replace_during_handoff(_seconds):
        replacement = joined | change
        client.hud_env.write_session(owner, replacement, replacement["session"], ["other-id"])

    monkeypatch.setattr(client.time, "sleep", replace_during_handoff)
    with client.waiter_lease(joined) as ack:
        assert ack == []
    assert not client.hud_env.waiter_path(owner).exists()


def test_waiter_lease_replaces_dead_pid_and_preserves_live_pid(tmp_path, monkeypatch):
    home = tmp_path / "home"
    sessions = home / ".config" / "tze-hud" / "sessions"
    sessions.mkdir(parents=True)
    sessions.chmod(0o700)
    monkeypatch.setenv("HOME", str(home))
    owner = 515151
    lease_path = sessions / f"{owner}.waiter"

    # Leftover lease with dead pid is unlinked and replaced via O_EXCL.
    dead = subprocess.run([sys.executable, "-c", "import os; print(os.getpid())"],
                          capture_output=True, text=True, check=True)
    lease_path.write_text(dead.stdout)
    lease_path.chmod(0o600)
    monkeypatch.setattr(client.time, "sleep", lambda _: None)
    with client.waiter_lease({"owner": owner}):
        assert lease_path.read_text().strip() == str(os.getpid())
    assert not lease_path.exists()

    # Live recorded pid: runs anyway and leaves the older lease untouched on exit.
    lease_path.write_text(f"{os.getpid()}\n")
    lease_path.chmod(0o600)
    with client.waiter_lease({"owner": owner}):
        assert lease_path.read_text().strip() == str(os.getpid())
    assert lease_path.exists() and lease_path.read_text().strip() == str(os.getpid())
    lease_path.unlink()


@pytest.mark.parametrize("sig", [signal.SIGTERM, signal.SIGINT])
def test_waiter_lease_unlinks_on_signal(tmp_path, sig):
    with LoopbackToolHarness(tmp_path / f"sig-{sig.name}") as h:
        h.block_clear = False
        # Hold the poll HTTP response open so we can signal portal_client while leasing.
        class HoldInput(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass
            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                h.received.set()
                h.release.wait(5)
                body = json.dumps(tool_response({"items": [], "remaining": 0})).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                try:
                    self.wfile.write(body)
                except OSError:
                    pass

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), HoldInput)
        srv.daemon_threads = True
        th = threading.Thread(target=lambda: srv.serve_forever(poll_interval=0.01), daemon=True)
        th.start()
        try:
            (h.home / ".config" / "tze-hud").chmod(0o700)
            sessions = h.home / ".config" / "tze-hud" / "sessions"
            sessions.mkdir(mode=0o700, parents=True)
            # Launch a dummy adapter child of THIS test process so inherited_session matches os.getpid().
            dummy = subprocess.Popen([sys.executable, "-c", "import sys; sys.stdin.read()"], stdin=subprocess.PIPE)
            try:
                rec = sessions / f"{os.getpid()}.json"
                rec.write_text(json.dumps({
                    "schema": 1, "host": "127.0.0.1",
                    "url": f"http://127.0.0.1:{srv.server_port}/mcp",
                    "session": "s-sig", "adapter": dummy.pid,
                }))
                rec.chmod(0o600)
                env = {**h.env}
                env.pop("HUD_HOST", None)
                proc = subprocess.Popen(
                    [sys.executable, h.worker_script, "poll", "--wait-ms", "30000"],
                    cwd=h.private_cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                )
                lease = sessions / f"{os.getpid()}.waiter"
                assert h.received.wait(3)
                assert lease.exists() and lease.read_text().strip() == str(proc.pid)
                proc.send_signal(sig)
                proc.communicate(timeout=3)
                assert not lease.exists()
            finally:
                dummy.communicate(timeout=3)
        finally:
            h.release.set()
            srv.shutdown()
            srv.server_close()
            th.join(2)
