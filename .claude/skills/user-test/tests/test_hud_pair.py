"""hud_pair.py against a fake HUD: file mode, rotation, and PSK never printed."""

from contextlib import contextmanager
import json
import hashlib
import os
import re
import select
import selectors
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from decimal import Decimal
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
CODE = "482913"
NOT_READY = "HUD session not ready; reconnect the tze-hud MCP server"


class FakeHud(BaseHTTPRequestHandler):
    issued = 0  # class-level: each successful pair mints a new key
    last_psk = ""
    requests = []
    modes = {}
    entered = {}
    release = threading.Event()
    condition = threading.Condition()
    grpc_target = "h:50051"
    sessions = set()  # live Mcp-Session-Id values
    opened = 0
    deletes = []  # session id per DELETE /mcp
    inputs = {}  # session id -> hud_input items for that session
    parents = {}
    card_slots = {}
    card_refusal = False
    card_encoded_gate = None
    card_publish_gate = None
    card_publish_expiry = None
    card_inspect_gate = None
    card_delayed_clears = None
    card_clipped = None
    card_default_ttl_ms = 60_000
    no_session = False
    reply_mode = False
    enforce_grace = False
    drop_resume_reply = False
    fail_ready_attempts = 0
    expire_on_ready = False
    adapter_nonces = {}
    pending_nonces = {}

    def do_DELETE(self):
        session = self.headers.get("Mcp-Session-Id")
        with self.condition:
            self.deletes.append(session)
            live = session in self.sessions
            self.sessions.discard(session)
            for sibling, parent in self.parents.items():
                if parent == session:
                    self.sessions.discard(sibling)
            self.condition.notify_all()
        self.reply(202 if live else 404, b"")

    def do_GET(self):
        if self.headers.get("Authorization") != f"Bearer {type(self).last_psk}":
            return self.reply(401, {"code": "UNAUTHORIZED"})
        self.reply(200, {"path": self.path})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/mcp":
            authorized = self.headers.get("Authorization") == f"Bearer {type(self).last_psk}"
            request_id = body.get("id")
            session = self.headers.get("Mcp-Session-Id")
            with self.condition:
                self.requests.append({"body": body, "authorized": authorized, "session": session,
                                      "protocol": self.headers.get("MCP-Protocol-Version")})
                self.entered.setdefault(request_id, threading.Event()).set()
                self.condition.notify_all()
            if not authorized:
                return self.reply(401, {"code": "UNAUTHORIZED"})
            if session is not None and (session not in self.sessions
                                        or self.modes.get(request_id) == "unknown-session"):
                return self.reply(404, b"")  # MCP: unknown session, nothing ran
            mode = self.modes.get(request_id)
            if mode == "hold":
                if not self.release.wait(70):
                    return
            if mode == "drop":
                return
            if mode == "invalid":
                return self.reply(200, "not a JSON-RPC object")
            if mode == "redirect":
                self.send_response(302)
                self.send_header("Location", f"http://{self.server.server_address[0]}:{self.server.server_port}/redirect")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if mode == "escaped_key":
                escaped = "".join(f"\\u{ord(c):04x}" for c in type(self).last_psk)
                data = (f'{{"jsonrpc":"2.0","id":{request_id},"result":{{"echo":"{escaped}"}}}}').encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            if mode in {"raw-overflow", "raw-nan", "raw-infinity", "raw-negative-infinity",
                        "raw-float-id", "raw-bool-id", "raw-finite"}:
                numeric = {"raw-overflow": "1e309", "raw-nan": "NaN", "raw-infinity": "Infinity",
                           "raw-negative-infinity": "-Infinity", "raw-finite": "0.125"}
                wire_id = "true" if mode == "raw-bool-id" else json.dumps(
                    float(request_id) if mode == "raw-float-id" else request_id
                )
                result = '{"value":' + numeric[mode] + '}' if mode in numeric else "{}"
                return self.reply(200, ('{"jsonrpc":"2.0","id":' + wire_id + ',"result":' + result + '}').encode())
            if mode == "trickle":
                self.send_response(200)
                self.send_header("Content-Length", "100000")
                self.end_headers()
                try:
                    self.wfile.write(b"{")
                    self.wfile.flush()
                    while not self.release.wait(0.1):
                        self.wfile.write(b" ")
                        self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError):
                    pass
                return
            method = body["method"]
            if method.startswith("notifications/"):
                if self.enforce_grace and session is not None and "id" not in body:
                    nonce = body.get("params", {}).get("adapter")
                    with self.condition:
                        if method == "notifications/tze-hud/adapter-ready":
                            if self.expire_on_ready:
                                type(self).expire_on_ready = False
                                self.sessions.discard(session)
                                self.adapter_nonces.pop(session, None)
                                self.pending_nonces.pop(session, None)
                                self.condition.notify_all()
                                return self.reply(404, b"")
                            if self.fail_ready_attempts > 0:
                                type(self).fail_ready_attempts -= 1
                                return self.reply(503, {"code": "UNAVAILABLE"})
                            if type(nonce) is int and nonce > 0 and self.pending_nonces.get(session) == nonce:
                                self.adapter_nonces[session] = nonce
                                self.pending_nonces[session] = 0
                                self.condition.notify_all()
                        elif method == "notifications/tze-hud/adapter-dead":
                            if type(nonce) is int and self.adapter_nonces.get(session, 0) == nonce:
                                self.sessions.discard(session)
                                self.adapter_nonces.pop(session, None)
                                self.pending_nonces.pop(session, None)
                                self.condition.notify_all()
                self.send_response(200)  # Current HUD convention, not spec202 fiction.
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            headers = {}
            if method == "initialize":
                result = {"protocolVersion": "2025-06-18", "serverInfo": {"name": "fake-upstream", "version": "fixture"},
                          "capabilities": {"tools": {"listChanged": False}}, "instructions": "upstream sentinel"}
                if mode == "grace":
                    result["_meta"] = {"tze-hud/adapter-grace": True}
                if mode == "rpc-error":
                    return self.reply(200, {"jsonrpc": "2.0", "id": request_id,
                                            "error": {"code": -32001, "message": "sessions unavailable"}})
                prior = body.get("params", {}).get("_meta", {}).get("tze-hud/resume")
                if prior and mode == "echo":
                    result["instructions"] = prior
                if prior and prior in self.sessions and mode != "legacy":
                    if self.enforce_grace:
                        meta = body.get("params", {}).get("_meta", {})
                        nonce = meta.get("tze-hud/adapter")
                        confirm = meta.get("tze-hud/adapter-confirm") is True
                        with self.condition:
                            if type(nonce) is int and nonce > 0 and nonce not in (
                                self.adapter_nonces.get(prior, 0),
                                self.pending_nonces.get(prior, 0),
                            ):
                                if confirm:
                                    self.pending_nonces[prior] = nonce
                                else:
                                    self.adapter_nonces[prior] = nonce
                                    self.pending_nonces[prior] = 0
                                self.condition.notify_all()
                                if self.drop_resume_reply:
                                    return
                    return self.reply(200, {"jsonrpc": "2.0", "id": request_id, "result": result},
                                      {"Mcp-Session-Id": prior})
                if not self.no_session:
                    with self.condition:
                        parent = body.get("params", {}).get("_meta", {}).get("tze.hud/parent")
                        if parent is not None and (parent not in self.sessions or self.card_refusal == "link"):
                            return self.reply(200, {"jsonrpc":"2.0", "id":request_id,
                                                    "error":{"code":-32602,"message":"invalid parent"}})
                        type(self).opened += 1
                        headers["Mcp-Session-Id"] = f"session-{type(self).opened}"
                        self.sessions.add(headers["Mcp-Session-Id"])
                        if self.enforce_grace:
                            self.adapter_nonces[headers["Mcp-Session-Id"]] = 0
                            self.pending_nonces[headers["Mcp-Session-Id"]] = 0
                        if parent is not None:
                            self.parents[headers["Mcp-Session-Id"]] = parent
            elif method == "tools/list":
                result = {"tools": [{"name": name, "description": "upstream sentinel", "inputSchema": {"type": "object"}}
                                    for name in ["hud_surfaces", "hud_publish", "hud_hold", "hud_clear", "hud_input"]]}
            elif method == "tools/call" and request_id == "tze-hud-card":
                if body["params"]["name"] == "hud_surfaces" and self.card_inspect_gate:
                    observed, released = self.card_inspect_gate
                    observed.set()
                    released.wait(3)
                value = self.card_call(session, body["params"])
                result = {"content": [{"type": "text", "text": json.dumps(value)}]}
                if value is None:
                    if self.card_refusal == "forbidden":
                        return self.reply(403, {"code": "FORBIDDEN"})
                    result["isError"] = True
                gate = None
                with self.condition:
                    if self.card_encoded_gate and value and value.get("items"):
                        gate = self.card_encoded_gate
                        type(self).card_encoded_gate = None
                    if self.card_publish_gate and body["params"]["name"] == "hud_publish":
                        gate = self.card_publish_gate
                        type(self).card_publish_gate = None
                if gate:
                    gate[0].set()
                    gate[1].wait(3)
            elif method == "tools/call" and self.reply_mode and body["params"].get("name") in ("hud_publish", "hud_clear", "hud_input"):
                name = body["params"]["name"]
                args = body["params"].get("arguments") or {}
                if name == "hud_publish":
                    value = {"ok": True}
                elif name == "hud_clear":
                    with self.condition:
                        surf = args.get("surface")
                        if surf and session in self.inputs:
                            self.inputs[session][:] = [i for i in self.inputs[session] if i.get("s") != surf]
                        self.condition.notify_all()
                    value = {"ok": True}
                else:
                    with self.condition:
                        items = self.inputs.setdefault(session, [])
                        ack = args.get("ack") or []
                        if ack:
                            items[:] = [i for i in items if i["id"] not in ack]
                            self.condition.notify_all()
                        if args.get("max_items") == 0:
                            value = {"items": [], "remaining": len(items)}
                        else:
                            wait_ms = args.get("wait_ms", 0)
                            def available():
                                if body["params"].get("_meta", {}).get("tze-hud/dock-only"):
                                    return [i for i in items if i["s"] == "dock:session"]
                                return list(items)
                            if wait_ms and not available():
                                self.condition.wait_for(
                                    lambda: bool(available()) or session not in self.sessions,
                                    wait_ms / 1000,
                                )
                            value = {"items": available(), "remaining": 0}
                result = {"content": [{"type": "text", "text": json.dumps(value)}]}
            elif method == "tools/call" and body["params"].get("name") == "hud_input" and session in self.inputs:
                text = json.dumps({"items": self.inputs[session]})
                result = {"content": [{"type": "text", "text": text}]}
            elif method == "tools/call":
                result = {"isError": True, "content": [{"type": "text", "text": '{"code":"FIXTURE","hint":"雪"}'}]}
            else:
                result = {}
            if mode == "large":
                result = {"content": "z" * 700000}
            try:
                return self.reply(200, {"jsonrpc": "2.0", "id": request_id, "result": result}, headers)
            except (BrokenPipeError, ConnectionResetError):
                return
        if self.path != "/pair" or body.get("code") != CODE:
            return self.reply(403, {"code": "PAIR_CODE_INVALID", "hint": "wrong code"})
        type(self).issued += 1
        psk = f"{type(self).issued:02d}" + "ab" * 31
        type(self).last_psk = psk
        self.reply(200, {"agent": body["agent"], "psk": psk, "mcp": "http://h:9090/mcp", "grpc": type(self).grpc_target})

    def reply(self, status, payload, headers=None):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def card_call(self, session, params):
        name, args = params["name"], params["arguments"]
        with self.condition:
            slots = self.card_slots.setdefault(session, {})
            if name == "hud_publish":
                if self.card_refusal:
                    return None
                assert args["content"]["type"] == "notification"
                ttl_ms = args.get("ttl_ms", self.card_default_ttl_ms)
                slots[args["key"]] = {**args, "ttl_ms": ttl_ms}
                self.condition.notify_all()
                expires = ttl_ms if self.card_publish_expiry is None else self.card_publish_expiry
                response = {"ok": True, "expires_in_ms": expires}
                if self.card_clipped is not None:
                    response["clipped"] = self.card_clipped
                return response
            if name == "hud_clear":
                if self.card_delayed_clears is None:
                    slots.pop(args["key"], None)
                else:
                    self.card_delayed_clears.append((session, args["key"]))
                self.condition.notify_all()
                return {"ok": True}
            if name == "hud_surfaces":
                return {"surfaces": [{"s": "zone:notification-area", "held": bool(slots),
                                      "expires_in_ms": max((a["ttl_ms"] for a in slots.values()), default=0)}]}
            if name == "hud_input":
                items = self.inputs.setdefault(session, [])
                items[:] = [item for item in items if item["id"] not in args.get("ack", [])]
                if args.get("max_items") == 0:
                    return {"items": []}
                self.condition.wait_for(lambda: items or session not in self.sessions,
                                        args.get("wait_ms", 0) / 1000)
                return {"items": list(items)}
            raise AssertionError("unexpected hook card tool")

    def log_message(self, *args):
        pass


@pytest.fixture
def hud(tmp_path, monkeypatch):
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    monkeypatch.delenv("TZE_HUD_ROSTER_REPLY", raising=False)
    FakeHud.issued = 0
    FakeHud.last_psk = ""
    FakeHud.grpc_target = "h:50051"
    FakeHud.requests, FakeHud.modes, FakeHud.entered = [], {}, {}
    FakeHud.sessions, FakeHud.opened, FakeHud.deletes, FakeHud.inputs = set(), 0, [], {}
    FakeHud.parents, FakeHud.card_slots, FakeHud.card_refusal = {}, {}, False
    FakeHud.card_encoded_gate, FakeHud.card_delayed_clears = None, None
    FakeHud.card_publish_gate, FakeHud.card_publish_expiry = None, None
    FakeHud.card_inspect_gate = None
    FakeHud.card_clipped = None
    FakeHud.card_default_ttl_ms = 60_000
    FakeHud.no_session = False
    FakeHud.reply_mode = False
    FakeHud.enforce_grace = False
    FakeHud.drop_resume_reply = False
    FakeHud.fail_ready_attempts = 0
    FakeHud.expire_on_ready = False
    FakeHud.adapter_nonces, FakeHud.pending_nonces = {}, {}
    FakeHud.release = threading.Event()
    server = ThreadingHTTPServer(("127.0.0.1", 0), FakeHud)
    # Handlers share FakeHud state. Finish every pending request before the
    # next test resets it, including card and reply long polls.
    server.daemon_threads = False
    thread = threading.Thread(target=lambda: server.serve_forever(poll_interval=0.01), daemon=True)
    thread.start()
    yield f"127.0.0.1:{server.server_port}", tmp_path
    with FakeHud.condition:
        FakeHud.sessions.clear()
        FakeHud.release.set()
        FakeHud.condition.notify_all()
    server.shutdown()
    server.server_close()
    thread.join(timeout=2)
    assert not thread.is_alive()


def pair_for_adapter(host, home):
    """Exercise real HTTP pairing without starting another CLI for setup."""
    with pytest.MonkeyPatch.context() as patch:
        patch.syspath_prepend(str(SCRIPTS))
        patch.setenv("HOME", str(home))
        import hud_pair

        assert hud_pair.main(["--host", host, "--code", CODE]) == 0


@pytest.fixture
def paired_home(hud):
    host, home = hud
    pair_for_adapter(host, home)
    return home


@pytest.fixture
def hook_listener(monkeypatch):
    """Real, nonblocking IPC endpoint for observing rejected hook requests."""
    monkeypatch.syspath_prepend(str(SCRIPTS))
    from hud_hook_socket import HookListener

    # Keep the UNIX socket path short independently of pytest's --basetemp.
    with tempfile.TemporaryDirectory(prefix="hud-preflight-") as runtime:
        monkeypatch.setenv("XDG_RUNTIME_DIR", runtime)
        listener = HookListener.open(os.getpid())
        assert listener is not None
        try:
            yield listener
        finally:
            listener.close()


def endpoint_file(home):
    return psk_file(home).with_suffix(".endpoint.json")


def wait_request(request_id, timeout=3):
    with FakeHud.condition:
        assert FakeHud.condition.wait_for(lambda: request_id in FakeHud.entered, timeout), f"no HTTP request {request_id}"


def owned_children(parent):
    try:
        ids = Path(f"/proc/{parent}/task/{parent}/children").read_text().split()
    except (FileNotFoundError, ProcessLookupError):
        ids = []
    result = {}
    for pid in ids:
        try:
            text = Path(f"/proc/{pid}/stat").read_text()
            values = text[text.rindex(")") + 2:].split()
            result[int(pid)] = {"start": values[19], "state": values[0], "parent": int(values[1])}
        except (FileNotFoundError, ProcessLookupError):
            pass
    return result


def child_live(pid, identity):
    try:
        text = Path(f"/proc/{pid}/stat").read_text()
    except (FileNotFoundError, ProcessLookupError):
        return False
    values = text[text.rindex(")") + 2:].split()
    # proc_pid_stat(5): zombie and dead are terminal. An adopted worker
    # can still run, so keep checking its start tick regardless of parent.
    return values[19] == identity["start"] and values[0] not in ("Z", "X", "x")


class AdapterProcess:
    """One real shipped entry or private same-loop injection, isolated fake HOME."""
    def __init__(self, home, *, host=None, config=".mcp.json", short=None, stall=None,
                 runtime=None, mirror=False, hook_rescope=False, watch=None, watch_fail=None,
                 observe=False, presence_seconds=None):
        project = SCRIPTS.parents[3]
        self.home = home
        self.short = short
        self.ready_complete = False
        self.short_deadline_marker = home / "enable-short-request-deadline"
        self.short_deadline_marker.unlink(missing_ok=True)
        self.env = {**os.environ, "HOME": str(home), "CLAUDE_PROJECT_DIR": str(project)}
        self.env.pop("HUD_HOST", None)
        self.env.pop("XDG_RUNTIME_DIR", None)
        self.env.pop("TZE_HUD_MIRROR", None)
        if runtime is not None:
            self.env["XDG_RUNTIME_DIR"] = str(runtime)
        if mirror:
            self.env["TZE_HUD_MIRROR"] = "1"
        if host is not None:
            self.env["HUD_HOST"] = host
        entry = json.loads((project / config).read_text())["mcpServers"]["tze-hud"]
        command = [entry["command"], *entry["args"]]
        self.trace = child = None
        if hook_rescope or observe or any(v is not None for v in (short, stall, watch, watch_fail, presence_seconds)):
            self.rescope_enabled = home / "enable-hook-rescope"
            self.reservation_guard = home / "guard-hook-reservation"
            if observe:
                self.trace, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            settings = {
                "short": short, "marker": str(self.short_deadline_marker),
                "presence_seconds": presence_seconds,
                "rescope": str(self.rescope_enabled) if hook_rescope else None,
                "reservation_guard": str(self.reservation_guard),
                "watch": watch.fileno() if watch else None, "watch_fail": watch_fail,
                "stall": stall,
                "trace": child.fileno() if child else None,
            }
            command = [sys.executable, "-u", str(Path(__file__).with_name("adapter_fixture.py")), json.dumps(settings)]
        try:
            self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                            env=self.env, bufsize=0, start_new_session=True,
                                            pass_fds=tuple(s.fileno() for s in (child, watch) if s))
        finally:
            if child:
                child.close()
        self.pidfd = os.pidfd_open(self.process.pid)
        self.children = {}
        self.buffer = bytearray()
        os.set_blocking(self.process.stdin.fileno(), False)
        os.set_blocking(self.process.stdout.fileno(), False)
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ)

    def __enter__(self):
        return self

    def wait_for(self, **expected):
        """Consume observed transitions in order, with one bounded hang guard."""
        end = time.monotonic() + 5
        state = None
        while (left := end - time.monotonic()) > 0:
            self.trace.settimeout(left)
            try:
                packet = self.trace.recv(8192)
            except TimeoutError:
                break
            assert packet, f"adapter exited before {expected}, last state {state}"
            state = json.loads(packet)
            if all(state[k] == v for k, v in expected.items()):
                return
        pytest.fail(f"adapter never reached {expected}, last state {state}")

    def sample(self):
        """Return the exact snapshot included in the cumulative cleanup set."""
        current = owned_children(self.process.pid)
        self.children.update(current)
        (self.home / "adapter-owned-identities.json").write_text(json.dumps(self.children))
        return current

    def send(self, method, request_id=None, params=None, *, raw=None):
        body = {"jsonrpc": "2.0", "method": method}
        if request_id is not None:
            body["id"] = request_id
        if params is not None:
            body["params"] = params
        data = memoryview((json.dumps(body, ensure_ascii=False).encode() if raw is None else raw) + b"\n")
        end = time.monotonic() + 3
        with selectors.DefaultSelector() as selector:
            selector.register(self.process.stdin, selectors.EVENT_WRITE)
            while data:
                assert selector.select(max(0, end - time.monotonic())), "stdin stalled"
                data = data[os.write(self.process.stdin.fileno(), data):]
        self.sample()

    def receive(self, timeout=3, *, strict=False):
        end = time.monotonic() + timeout
        while b"\n" not in self.buffer:
            self.sample()
            assert self.selector.select(max(0, end - time.monotonic())), "no protocol response"
            data = os.read(self.process.stdout.fileno(), 16384)
            assert data, "adapter stdout ended"
            self.buffer.extend(data)
        line, _, rest = self.buffer.partition(b"\n")
        self.buffer = bytearray(rest)
        if not strict:
            return json.loads(line)

        def reject_constant(_):
            raise ValueError("nonfinite numeric token")

        try:
            response = json.loads(line, parse_float=Decimal, parse_constant=reject_constant)
        except (ValueError, UnicodeError):
            raise AssertionError("adapter emitted invalid numeric JSON on MCP stdout") from None
        assert isinstance(response, dict) and response.get("jsonrpc") == "2.0", "invalid MCP response object"
        request_id = response.get("id")
        assert (request_id is None and "error" in response) or type(request_id) in (str, int), "invalid MCP response ID"
        return response

    def ready(self):
        self.send("initialize", 1, {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}})
        result = self.receive()
        assert result["result"]["serverInfo"]["name"] == "fake-upstream"
        self.send("notifications/initialized")
        self.send("ping", 2)
        assert self.receive() == {"jsonrpc": "2.0", "id": 2, "result": {}}
        self.ready_complete = True
        return result

    def enable_short_request_deadline(self):
        assert self.short is not None
        assert self.ready_complete, "adapter must finish readiness before shortening its request deadline"
        self.short_deadline_marker.touch()

    def stop(self, sig=None):
        self.sample()
        if self.process.poll() is None:
            if sig is None:
                self.process.stdin.close()
            else:
                signal.pidfd_send_signal(self.pidfd, sig)
        self.process.wait(timeout=3)
        end = time.monotonic() + 3
        for pid, identity in self.children.items():
            try:
                fd = os.pidfd_open(pid)
            except ProcessLookupError:
                continue
            try:
                if child_live(pid, identity):
                    with selectors.DefaultSelector() as exited:
                        exited.register(fd, selectors.EVENT_READ)
                        assert exited.select(max(0, end - time.monotonic())), "owned worker stayed LIVE"
            finally:
                os.close(fd)
        assert not any(child_live(pid, identity) for pid, identity in self.children.items())
        self.stderr = self.process.stderr.read().decode()
        assert "Traceback" not in self.stderr
        return self.process.returncode

    def __exit__(self, *_):
        try:
            self.stop()
        finally:
            for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
                if not stream.closed:
                    stream.close()
            self.selector.close()
            if self.trace:
                self.trace.close()
            os.close(self.pidfd)


def pair(host, home, code=CODE, *extra):
    env = {**os.environ, "HOME": str(home), "HUD_HOST": host}
    return subprocess.run(
        [sys.executable, str(SCRIPTS / "hud_pair.py"), "--code", code, *extra],
        capture_output=True, text=True, env=env,
    )


def psk_file(home):
    return home / ".config" / "tze-hud" / "127.0.0.1.psk"


HOOK = SCRIPTS.parents[1] / "hud-projection/scripts/portal_hook.py"
PROMPT = "e53cb2ed-891a-4c88-9a7b-c64a41f06cf2"
STATE_METHOD = "notifications/tze/session_state"


@contextmanager
def hook_process(hook_input, env, *, hook, command=None):
    raw = hook_input if isinstance(hook_input, bytes) else json.dumps(hook_input).encode()
    proc = subprocess.Popen(command or [sys.executable, str(hook)], env=env, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        proc.stdin.write(raw)
        proc.stdin.close()
        proc.stdin = None
        yield proc
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=3)


def hook_event(adapter, event, **fields):
    payload = {"hook_event_name": event, "session_id": "fixture",
               "prompt_id": PROMPT, **fields}
    result = subprocess.run([sys.executable, str(HOOK)], input=json.dumps(payload).encode(),
                            capture_output=True, timeout=2, env=adapter.env)
    assert (result.returncode, result.stdout, result.stderr) == (0, b"", b"")


def wait_call(predicate, timeout=3):
    with FakeHud.condition:
        assert FakeHud.condition.wait_for(lambda: any(map(predicate, FakeHud.requests)), timeout)
        return next(filter(predicate, FakeHud.requests))


def wait_state(state, session=None):
    return wait_call(lambda entry: entry["body"]["method"] == STATE_METHOD
                     and entry["body"]["params"]["state"] == state
                     and (session is None or entry["session"] == session))


def card_calls(name):
    return [entry for entry in FakeHud.requests if entry["body"].get("id") == "tze-hud-card"
            and entry["body"].get("params", {}).get("name") == name]


def wait_card(kind="question"):
    with FakeHud.condition:
        assert FakeHud.condition.wait_for(
            lambda: any(kind in slots for slots in FakeHud.card_slots.values()), 3,
        )
        return next((session, slots[kind]) for session, slots in FakeHud.card_slots.items() if kind in slots)


def deliver_card_action(session, key, item_id, action, **fields):
    with FakeHud.condition:
        items = FakeHud.inputs.setdefault(session, [])
        items.append({"s": "zone:notification-area", "key": key, "id": item_id,
                      "action": action, **fields})
        FakeHud.condition.notify_all()


def card_peer(adapter, *, kind="question", ttl_ms=4000, reject_clipped=None):
    runtime = Path(adapter.env["XDG_RUNTIME_DIR"])
    peer = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    peer.settimeout(2)
    peer.connect(str(runtime / "tze-hud" / f"claude-{os.getpid()}.sock"))
    packet = {"v": 1, "op": "card", "kind": kind, "title": "fixture",
              "body": "", "actions": ["Continue"]}
    if ttl_ms is not None:
        packet["ttl_ms"] = ttl_ms
    if reject_clipped is not None:
        packet["reject_clipped"] = reject_clipped
    peer.sendall(json.dumps(packet).encode())
    return peer


def receive_card(peer):
    return json.loads(peer.recv(16384))


def test_card_client_uses_a_sibling_and_acks_only_its_input(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            command = [sys.executable, "-c",
                       "import json,runpy,sys; request=runpy.run_path(sys.argv[1])['request_card']; "
                       "print(json.dumps(request('question','Fixture','', ['dismiss'], timeout_ms=4000)))",
                       str(HOOK)]
            with subprocess.Popen(command, env=adapter.env, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE) as client:
                sibling, card = wait_card()
                primary = FakeHud.parents[sibling]
                assert sibling != primary
                assert card["surface"] == "zone:notification-area" and card["key"] == "question"
                action = card["content"]["actions"][0]["callback_id"]
                assert re.fullmatch(r"[0-9a-f]{16}\.0", action)
                FakeHud.inputs[primary] = []
                FakeHud.modes[99] = "hold"
                adapter.send("tools/call", 99, {"name":"hud_input", "arguments":{"wait_ms":1000}})
                assert wait_call(lambda entry: entry["body"].get("id") == 99)["session"] == primary
                deliver_card_action(sibling, "question", "answer1", action)
                out, err = client.communicate(timeout=3)
                assert (client.returncode, err, json.loads(out)) == (0, b"", {"end":"answer", "index":0})
            assert wait_call(lambda entry: entry["body"].get("params", {}).get("arguments", {}).get("ack")
                             == ["answer1"])["session"] == sibling
            FakeHud.release.set()
            assert json.loads(adapter.receive()["result"]["content"][0]["text"]) == {"items":[]}
            assert not card_calls("hud_clear")
            assert sum(entry["body"]["params"]["arguments"].get("wait_ms") == 0
                       for entry in card_calls("hud_input")) == 1


def test_disconnect_clears_one_card_and_refusal_logs_no_content(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            with card_peer(adapter, kind="nudge") as peer:
                assert receive_card(peer) == {"ok": True, "expires_in_ms": 4000}
            clear = wait_call(lambda entry: entry["body"].get("params", {}).get("name") == "hud_clear")
            assert clear["body"]["params"]["arguments"] == {
                "surface":"zone:notification-area", "key":"nudge",
            }
            FakeHud.card_refusal = True
            with card_peer(adapter) as peer:
                assert receive_card(peer) == {"end":"error"}
            assert len(card_calls("hud_clear")) == 1
        assert re.search(r"card delivery failed \[[a-f0-9]{12}\]", adapter.stderr)
        assert "fixture" not in adapter.stderr and FakeHud.last_psk not in adapter.stderr


@pytest.mark.parametrize("source", ["retained", "encoded", "old-callback"])
def test_replacement_keeps_option_d_when_old_input_crosses_the_worker(hud, source):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            with card_peer(adapter) as old:
                assert receive_card(old)["ok"] is True
                sibling, old_card = wait_card()
                old_action = old_card["content"]["actions"][0]["callback_id"]
                if source == "encoded":
                    encoded, release = threading.Event(), threading.Event()
                    FakeHud.card_encoded_gate = (encoded, release)
                    deliver_card_action(sibling, "question", "old", "dismiss", kind="dismiss")
                    assert encoded.wait(2)
                with card_peer(adapter) as new:
                    assert receive_card(new)["ok"] is True
                    assert receive_card(old) == {"end":"superseded"}
                    current = wait_card()[1]["content"]["actions"][0]["callback_id"]
                    assert current != old_action
                    if source == "encoded":
                        release.set()
                    elif source == "retained":
                        deliver_card_action(sibling, "question", "old", "dismiss", kind="dismiss")
                    else:
                        deliver_card_action(sibling, "question", "old", old_action)
                        deliver_card_action(sibling, "question", "old", old_action)
                    ack = wait_call(lambda entry: "old" in entry["body"].get("params", {})
                                    .get("arguments", {}).get("ack", []))
                    assert ack["session"] == sibling
                    if source == "old-callback":
                        deliver_card_action(sibling, "question", "actual", current)
                        assert receive_card(new) == {"end":"answer", "index":0}
                    else:
                        assert receive_card(new) == {"end":"dismissed"}
                assert not card_calls("hud_clear")


@pytest.mark.parametrize("cascade", [False, True])
def test_scope_loss_cancels_waiters_and_relinks_on_the_next_card(hud, cascade):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            with card_peer(adapter) as live:
                assert receive_card(live)["ok"] is True
                old_sibling, _ = wait_card()
                old_parent = FakeHud.parents[old_sibling]
                with FakeHud.condition:
                    FakeHud.sessions.remove(old_sibling)
                    FakeHud.card_slots.pop(old_sibling)
                    if cascade:
                        FakeHud.sessions.remove(old_parent)
                    FakeHud.condition.notify_all()
                assert receive_card(live) == {"end":"cancelled"}
            assert FakeHud.opened == 2
            with card_peer(adapter) as next_card:
                assert receive_card(next_card)["ok"] is True
                sibling, card = wait_card()
                parent = FakeHud.parents[sibling]
                assert sibling != old_sibling
                assert (parent != old_parent) == cascade
                links = [e["body"]["params"]["_meta"]["tze.hud/parent"] for e in FakeHud.requests
                         if "tze.hud/parent" in e["body"].get("params", {}).get("_meta", {})]
                assert links == [old_parent, parent]
                deliver_card_action(sibling, "question", "new", card["content"]["actions"][0]["callback_id"])
                assert receive_card(next_card) == {"end":"answer", "index":0}


@pytest.mark.parametrize("failure", ["link", "unreachable"])
def test_card_admission_fails_without_a_wait_or_a_second_initialize(hud, failure):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            if failure == "link":
                FakeHud.card_refusal = "link"
            else:
                FakeHud.modes["tze-hud-card"] = "drop"
            with card_peer(adapter) as peer:
                assert receive_card(peer) == {"end":"error"}
                assert peer.recv(1) == b""
            linked = [entry for entry in FakeHud.requests if entry["body"].get("id") == "tze-hud-card"]
            assert len(linked) == 1 and linked[0]["body"]["method"] == "initialize"
            assert not card_calls("hud_input") and not card_calls("hud_publish")


@pytest.mark.parametrize("other_kind", [False, True])
def test_card_zone_hold_rearms_without_clearing(hud, other_kind):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            with card_peer(adapter, ttl_ms=180) as question:
                assert receive_card(question)["expires_in_ms"] == 180
                sibling, card = wait_card()
                if other_kind:
                    nudge = card_peer(adapter, kind="nudge", ttl_ms=700)
                    assert receive_card(nudge)["ok"] is True
                    with FakeHud.condition:
                        FakeHud.card_slots[sibling].pop("question")
                else:
                    nudge = None
                try:
                    # A new poll after inspection proves the held zone has
                    # rearmed. An erroneous expiry would already be readable.
                    def rearmed():
                        inspected = False
                        for request in FakeHud.requests[start:]:
                            if request["session"] != sibling:
                                continue
                            params = request["body"].get("params", {})
                            if params.get("name") == "hud_surfaces":
                                inspected = True
                            if (inspected and params.get("name") == "hud_input"
                                    and params["arguments"].get("wait_ms", 0) > 0):
                                return True
                        return False

                    with FakeHud.condition:
                        start = len(FakeHud.requests)
                        assert FakeHud.condition.wait_for(rearmed, 3)
                    assert not select.select([question], [], [], 0)[0]
                    question.settimeout(3)
                    if other_kind:
                        with FakeHud.condition:
                            FakeHud.card_slots[sibling].clear()
                        assert receive_card(question) == {"end":"expired"}
                        assert receive_card(nudge) == {"end":"expired"}
                    else:
                        deliver_card_action(sibling, "question", "unlocked", card["content"]["actions"][0]["callback_id"])
                        assert receive_card(question) == {"end":"answer", "index":0}
                    assert not card_calls("hud_clear")
                finally:
                    if nudge is not None:
                        nudge.close()


def test_delayed_clear_may_cancel_replacement_and_is_not_retried(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            FakeHud.card_delayed_clears = []
            with card_peer(adapter) as old:
                assert receive_card(old)["ok"] is True
                sibling, _ = wait_card()
            with FakeHud.condition:
                assert FakeHud.condition.wait_for(lambda: bool(FakeHud.card_delayed_clears), 2)
            with card_peer(adapter, ttl_ms=180) as new:
                assert receive_card(new)["ok"] is True
                with FakeHud.condition:
                    assert FakeHud.card_delayed_clears == [(sibling, "question")]
                    FakeHud.card_slots[sibling].pop("question")
                assert receive_card(new) == {"end":"expired"}
            assert len(card_calls("hud_clear")) == 1
            assert len(card_calls("hud_surfaces")) == 1


def test_accepted_action_wins_when_it_empties_the_zone_during_expiry_inspection(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            inspection, release = threading.Event(), threading.Event()
            FakeHud.card_inspect_gate = (inspection, release)
            with card_peer(adapter, ttl_ms=50) as peer:
                assert receive_card(peer)["ok"] is True
                sibling, card = wait_card()
                assert inspection.wait(2)
                with FakeHud.condition:
                    FakeHud.card_slots[sibling].pop("question")
                deliver_card_action(sibling, "question", "during-inspect",
                                    card["content"]["actions"][0]["callback_id"])
                release.set()
                assert receive_card(peer) == {"end":"answer", "index":0}
            assert not card_calls("hud_clear")


def test_two_adapters_isolate_cards_and_keep_all_four_model_slots(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-a-") as runtime_a, tempfile.TemporaryDirectory(prefix="hud-b-") as runtime_b:
        with AdapterProcess(home, host=host, runtime=runtime_a) as first, AdapterProcess(home, host=host, runtime=runtime_b) as second:
            first.ready()
            second.ready()
            for request_id in range(50, 54):
                FakeHud.modes[request_id] = "hold"
                second.send("ping", request_id)
                wait_call(lambda entry: entry["body"].get("id") == request_id)
            with card_peer(first) as a:
                assert receive_card(a)["ok"] is True
                a_scope, a_card = wait_card()
                with card_peer(second) as b:
                    assert receive_card(b)["ok"] is True
                    b_scope, = FakeHud.card_slots.keys() - {a_scope}
                    b_card = FakeHud.card_slots[b_scope]["question"]
                    assert FakeHud.parents[a_scope] != FakeHud.parents[b_scope]
                    deliver_card_action(b_scope, "question", "B", b_card["content"]["actions"][0]["callback_id"])
                    assert receive_card(b) == {"end":"answer", "index":0}
                    deliver_card_action(a_scope, "question", "A", a_card["content"]["actions"][0]["callback_id"])
                    assert receive_card(a) == {"end":"answer", "index":0}
            FakeHud.release.set()
            assert {second.receive()["id"] for _ in range(4)} == set(range(50, 54))


@pytest.mark.parametrize("clipped", [{"body": 42}, {"title": 10}, {"actions": 3}, ["body"]])
def test_reject_clipped_clears_supersedes_and_flushes_final_ack(hud, clipped):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            with card_peer(adapter, kind="permission", reject_clipped=True) as prior:
                assert receive_card(prior)["ok"] is True
                sibling, prior_card = wait_card("permission")
                # Deliver a stale callback so Poll #1 populates CardLane.ack and Poll #2 blocks with it.
                deliver_card_action(sibling, "permission", "stale-ack-id", "deadbeef.0")
                wait_call(
                    lambda entry: entry["session"] == sibling
                    and entry["body"].get("params", {}).get("name") == "hud_input"
                    and entry["body"]["params"]["arguments"].get("ack") == ["stale-ack-id"]
                    and entry["body"]["params"]["arguments"].get("wait_ms", 0) > 0
                )
                FakeHud.card_clipped = clipped
                with card_peer(adapter, kind="permission", reject_clipped=True) as next_peer:
                    assert receive_card(next_peer) == {"end": "clipped"}
                    assert receive_card(prior) == {"end": "superseded"}
                    clipped_action = card_calls("hud_publish")[-1]["body"]["params"]["arguments"]["content"]["actions"][0]["callback_id"]
                clear = wait_call(lambda entry: entry["body"].get("params", {}).get("name") == "hud_clear")
                assert clear["body"]["params"]["arguments"] == {
                    "surface": "zone:notification-area", "key": "permission",
                }
                # Pending ACK is flushed via final_ack (max_items=0, wait_ms=0) once no live waiters remain.
                ack_call = wait_call(
                    lambda entry: entry["session"] == sibling
                    and entry["body"].get("params", {}).get("name") == "hud_input"
                    and entry["body"]["params"]["arguments"] == {
                        "wait_ms": 0, "max_items": 0, "ack": ["stale-ack-id"],
                    }
                )
                assert ack_call["session"] == sibling
                # A late callback carrying the clipped card's nonce is ACKed and dropped on the next sibling poll.
                deliver_card_action(sibling, "permission", "late-clipped", clipped_action)
                FakeHud.card_clipped = None
                with card_peer(adapter, kind="question") as other:
                    assert receive_card(other)["ok"] is True
                    dropped = wait_call(
                        lambda entry: "late-clipped" in entry["body"].get("params", {}).get("arguments", {}).get("ack", [])
                    )
                    assert dropped["session"] == sibling
                    q_card = wait_card("question")[1]
                    deliver_card_action(sibling, "question", "q-ok", q_card["content"]["actions"][0]["callback_id"])
                    assert receive_card(other) == {"end": "answer", "index": 0}


@pytest.mark.parametrize(("reject_clipped", "clipped"), [
    (None, {"body": 42}),
    (False, ["body"]),
    (True, {}),
    (True, []),
])
def test_non_reject_or_empty_clipped_admits_card_normally(hud, reject_clipped, clipped):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            FakeHud.card_clipped = clipped
            with card_peer(adapter, kind="permission", reject_clipped=reject_clipped) as peer:
                assert receive_card(peer)["ok"] is True
                sibling, card = wait_card("permission")
                deliver_card_action(sibling, "permission", "ok-1", card["content"]["actions"][0]["callback_id"])
                assert receive_card(peer) == {"end": "answer", "index": 0}
            assert not card_calls("hud_clear")


def test_live_hook_state_and_mirror_share_the_primary_scope(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-hook-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, mirror=True) as adapter:
            adapter.ready()
            path = Path(runtime) / "tze-hud" / f"claude-{os.getpid()}.sock"
            assert path.is_socket()
            hook_event(adapter, "UserPromptSubmit")
            primary = wait_state("working")["session"]
            assert primary is not None
            hook_event(adapter, "PreToolUse", tool_name="AskUserQuestion",
                       tool_use_id="tool-q", tool_input={"body": "ignored private canary"})
            assert wait_state("blocked")["body"]["params"] == {"state": "blocked", "reason": "question"}
            hook_event(adapter, "PostToolUse", tool_name="AskUserQuestion", tool_use_id="tool-q")
            hook_event(adapter, "Stop", last_assistant_message="Fixture finished.")
            assert wait_state("done")["session"] == primary
            final = wait_call(lambda entry: entry["body"].get("params", {}).get("arguments", {}).get("content")
                              == "Fixture finished.")
            assert final["session"] == primary
            assert final["body"]["params"]["arguments"]["surface"] == "portal:fixture"
            assert "private canary" not in json.dumps(FakeHud.requests)
            adapter.send("ping", 100)
            assert adapter.receive()["id"] == 100
        assert not path.exists()
        assert FakeHud.deletes == [primary]


def test_todo_counts_only_change_private_presence_not_the_transcript(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-todo-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            adapter.env.pop("TZE_HUD_TODO_PROGRESS", None)

            def todo(statuses, event="PostToolUse", **fields):
                tasks = [{"status": status, "content": "private canary"} for status in statuses]
                hook_event(adapter, event, tool_name="TodoWrite", tool_use_id="tool-t",
                           tool_input={"todos": tasks}, **fields)

            def ping():
                adapter.send("ping", 101)
                return adapter.receive()

            baseline = ping()
            todo(["completed"])
            primary = wait_state("working")["session"]
            adapter.env["TZE_HUD_TODO_PROGRESS"] = "1"
            todo(["completed"], agent_id="sub")
            todo(["completed"], "PostToolUseFailure")
            todo(["completed", "unknown"])
            todo(["completed", "in_progress", "pending"])
            wait_call(lambda e: e["body"].get("params", {}).get("progress") == [1, 3])
            todo(["completed", "completed", "pending"])
            wait_call(lambda e: e["body"].get("params", {}).get("progress") == [2, 3])
            todo([])
            hook_event(adapter, "Notification", notification_type="permission_prompt")
            assert wait_state("blocked")["body"]["params"] == {"state": "blocked", "reason": "permission"}
            todo(["pending"])
            wait_call(lambda e: e["body"].get("params", {}).get("progress") == [0, 1])
            hook_event(adapter, "SessionEnd", reason="clear")
            hook_event(adapter, "SessionStart", source="clear")
            todo(["completed"])  # late event from the closed prompt
            hook_event(adapter, "Stop", prompt_id="a" + PROMPT[1:])
            assert wait_state("done")["body"]["params"] == {"state": "done"}
            assert ping() == baseline and baseline["id"] == 101
            assert "private canary" not in json.dumps(FakeHud.requests)
            states = [r["body"]["params"] for r in FakeHud.requests if r["body"]["method"] == STATE_METHOD]
            assert [s["progress"] for s in states if "progress" in s] == [[1, 3], [2, 3], [0, 1]]
            assert all(r["session"] == primary for r in FakeHud.requests if r["body"]["method"] == STATE_METHOD)
            assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)


def test_malformed_packets_and_unsafe_listener_leave_model_calls_intact(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-hook-") as runtime:
        directory = Path(runtime) / "tze-hud"
        directory.mkdir()
        directory.chmod(0o750)
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            assert list(directory.iterdir()) == []
        directory.chmod(0o700)
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            path = directory / f"claude-{os.getpid()}.sock"
            for packet in (b"{", b"*" * (16 * 1024 + 1)):
                with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
                    peer.settimeout(2)
                    peer.connect(str(path))
                    peer.sendall(packet)
                    assert peer.recv(1) == b""
            assert all(entry["body"]["method"] != STATE_METHOD for entry in FakeHud.requests)
            hook_event(adapter, "UserPromptSubmit")
            assert wait_state("working")["session"] is not None
            adapter.send("ping", 100)
            assert adapter.receive()["id"] == 100
            assert all(entry["body"]["method"] != "tools/call" for entry in FakeHud.requests)


def test_internal_state_404_reinitializes_once_and_resends_current_state(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-hook-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            original, = FakeHud.sessions
            with FakeHud.condition:
                FakeHud.sessions.clear()
            hook_event(adapter, "UserPromptSubmit")
            started = wait_state("working", original)
            assert started["session"] == original
            wait_state("working", "session-2")
            FakeHud.reply_mode = True
            adapter.send("tools/call", 99, {"name": "hud_publish", "arguments": {}})
            assert next_tool_text(adapter) == {"ok": True, "restarted": True}
            adapter.send("ping", 100)
            assert adapter.receive()["id"] == 100
            assert FakeHud.opened == 2


def test_hook_lane_does_not_take_one_of_the_four_model_workers(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-hook-") as runtime:
        # Test worker capacity. Keep the held hook alive across the four serial
        # request waits even when process startup exceeds the normal one second.
        with AdapterProcess(home, host=host, runtime=runtime, presence_seconds=20) as adapter:
            adapter.ready()
            ids = ["model-1", "model-2", "model-3", "model-4"]
            FakeHud.modes.update({request_id: "hold" for request_id in [*ids, None]})
            hook_event(adapter, "UserPromptSubmit")
            wait_state("working")
            for request_id in ids:
                adapter.send("ping", request_id)
                wait_request(request_id)
            assert len(owned_children(adapter.process.pid)) == 5
            assert not adapter.selector.select(0)
            FakeHud.release.set()
            assert {adapter.receive()["id"] for _ in ids} == set(ids)


def test_failed_mirror_delivery_logs_only_a_category_and_key_hash(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-hook-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, mirror=True) as adapter:
            adapter.ready()
            FakeHud.modes["tze-hud-presence"] = "drop"
            hook_event(adapter, "Stop", last_assistant_message="synthetic final canary")
            wait_request("tze-hud-presence")
            with selectors.DefaultSelector() as selector:
                selector.register(adapter.process.stderr, selectors.EVENT_READ)
                assert selector.select(2), "mirror failure was not logged"
            detail = adapter.process.stderr.readline().decode().strip()
            assert re.fullmatch(r"hud_mcp_stdio: presence delivery failed \[[a-f0-9]{12}\]", detail)
            assert FakeHud.last_psk not in detail


def test_pair_writes_0600_file_and_never_prints_the_psk(hud):
    host, home = hud
    result = pair(host, home)
    assert result.returncode == 0, result.stderr
    psk = psk_file(home).read_text().strip()
    assert len(psk) == 64
    assert stat.S_IMODE(psk_file(home).stat().st_mode) == 0o600
    assert psk not in result.stdout + result.stderr
    assert json.loads(result.stdout)["psk_file"] == str(psk_file(home))

    record = json.loads(endpoint_file(home).read_text())
    assert record == {"schema": 2, "mcp_url": f"http://{host}/mcp", "psk_sha256": hashlib.sha256(psk.encode()).hexdigest(),
                      "grpc_target": "h:50051"}
    assert stat.S_IMODE(endpoint_file(home).stat().st_mode) == 0o600
    assert psk not in endpoint_file(home).read_text()
    for config in [".mcp.json", ".claude/skills/hud-projection/mcp.template.json", ".claude/skills/th-hud-publish/mcp.template.json"]:
        with AdapterProcess(home, config=config) as adapter:
            adapter.ready()
            adapter.send("tools/list", 3)
            tools = adapter.receive()["result"]["tools"]
            assert [t["name"] for t in tools] == ["hud_surfaces", "hud_publish", "hud_hold", "hud_clear", "hud_input"]
            assert all(t["description"] == "upstream sentinel" for t in tools)
        assert psk not in adapter.stderr
    assert all(r["authorized"] for r in FakeHud.requests)


def test_repair_rotates_the_key(hud):
    host, home = hud
    pair(host, home)
    first = psk_file(home).read_text()
    assert pair(host, home).returncode == 0
    assert psk_file(home).read_text() != first
    assert stat.S_IMODE(psk_file(home).stat().st_mode) == 0o600

    with AdapterProcess(home) as adapter:
        adapter.ready()
        assert pair(host, home).returncode == 0
        rotated = psk_file(home).read_text().strip()
        assert json.loads(endpoint_file(home).read_text())["psk_sha256"] == hashlib.sha256(rotated.encode()).hexdigest()
        adapter.send("ping", 3)
        assert adapter.receive()["result"] == {}
        assert FakeHud.requests[-1]["authorized"]
        record = json.loads(endpoint_file(home).read_text())
        record["psk_sha256"] = "0" * 64
        endpoint_file(home).write_text(json.dumps(record))
        previous = len(FakeHud.requests)
        adapter.send("ping", 4)
        assert adapter.receive()["error"]["code"] == -32603
        assert len(FakeHud.requests) == previous


def test_wrong_code_reports_the_code_and_writes_nothing(hud):
    host, home = hud
    result = pair(host, home, "000000")
    assert result.returncode != 0
    assert "PAIR_CODE_INVALID" in result.stderr
    assert not psk_file(home).exists()

    assert not endpoint_file(home).exists()
    with AdapterProcess(home) as adapter:
        assert adapter.stop() != 0
        assert adapter.process.stdout.read() == b""
        assert "hud_pair.py --host <HUD-address[:port]> --code <on-screen-code>" in adapter.stderr
    assert not FakeHud.requests


def test_write_failure_has_no_traceback_and_no_psk(hud):
    host, home = hud
    psk_file(home).mkdir(parents=True)  # a directory where the file must go
    (psk_file(home) / "x").write_text("x")
    result = pair(host, home)
    assert result.returncode == 1
    assert "hud_pair: IsADirectoryError talking to the HUD or writing the PSK file" in result.stderr
    assert "Traceback" not in result.stderr
    assert "ab" * 31 not in result.stdout + result.stderr

    assert not endpoint_file(home).exists()
    (psk_file(home) / "x").unlink()
    psk_file(home).rmdir()
    endpoint_file(home).mkdir()
    (endpoint_file(home) / "x").write_text("endpoint obstruction")
    partial = pair(host, home)
    assert partial.returncode == 1 and psk_file(home).is_file()
    assert "IsADirectoryError" in partial.stderr and not partial.stdout
    assert "Traceback" not in partial.stderr and FakeHud.last_psk not in partial.stderr
    (endpoint_file(home) / "x").unlink()
    endpoint_file(home).rmdir()
    assert pair(host, home).returncode == 0
    for request_id, mode in [(31, "invalid"), (32, "drop")]:
        FakeHud.modes[request_id] = mode
        with AdapterProcess(home) as adapter:
            adapter.ready()
            adapter.send("tools/call", request_id, {"name": "hud_publish", "arguments": {"surface": "zone:fixture", "content": "雪"}})
            assert adapter.receive()["error"]["code"] == -32603
        assert sum(r["body"].get("id") == request_id for r in FakeHud.requests) == 1
        assert FakeHud.last_psk not in adapter.stderr


def test_hud_env_derives_urls_and_reads_the_file(hud, monkeypatch):
    host, home = hud
    monkeypatch.syspath_prepend(str(SCRIPTS))
    monkeypatch.setenv("HOME", str(home))
    import hud_env

    assert hud_env.mcp_url("100.1.2.3") == "http://100.1.2.3:9090/mcp"
    assert hud_env.mcp_url("http://h:8080") == "http://h:8080/mcp"
    assert hud_env.grpc_target("h:8080") == "h:50051"
    with pytest.raises(hud_env.HudEnvError, match="pair first"):
        hud_env.load_psk("h")
    pair(host, home)
    assert hud_env.load_psk("127.0.0.1:1") == psk_file(home).read_text().strip()
    assert hud_env.grpc_target(host) == "h:50051"

    # Ordinary clients share these origins; parsing strips brackets from the
    # hostname identity used by the paired file, but HTTP authorities need them.
    from urllib.parse import urlsplit

    for address in ("::1", "fd7a:115c:a1e0::1"):
        key_file = home / ".config" / "tze-hud" / f"{address}.psk"
        key_file.write_bytes(psk_file(home).read_bytes())
        key_file.chmod(0o600)
        try:
            for raw, port in [(f"[{address}]", 9090), (f"[{address}]:8080", 8080),
                              (f"http://[{address}]/", 9090), (f"http://[{address}]:8080/mcp", 8080)]:
                origin = f"http://[{address}]:{port}"
                assert hud_env.hostname(raw) == address
                assert hud_env.psk_path(raw) == key_file
                assert hud_env.mcp_url(raw) == f"{origin}/mcp"
                assert hud_env.base_url(raw) == origin
                parsed = urlsplit(hud_env.mcp_url(raw))
                assert (parsed.hostname, parsed.port, parsed.path) == (address, port, "/mcp")
                assert hud_env.grpc_target(raw) == f"[{address}]:50051"
                with monkeypatch.context() as ipv6_env:
                    ipv6_env.setenv("HUD_HOST", raw)
                    assert hud_env.resolve() == (f"{origin}/mcp", hud_env.load_psk(raw))
                    assert hud_env.base_url() == origin
                    assert hud_env.adapter_endpoint()["url"] == f"{origin}/mcp"
        finally:
            key_file.unlink()
    # Disabled/pending/failed gRPC still permits MCP pairing and stdio use;
    # every gRPC client resolves through this helper instead of inventing :50051.
    for advertised in [None, "[fd7a:115c:a1e0::1]:50072"]:
        FakeHud.grpc_target = advertised
        result = pair(host, home)
        assert result.returncode == 0, result.stderr
        assert json.loads(result.stdout)["grpc"] == advertised
        assert json.loads(endpoint_file(home).read_text())["grpc_target"] == advertised
        if advertised is None:
            with pytest.raises(hud_env.HudEnvError, match="no available gRPC listener"):
                hud_env.grpc_target(host)
        else:
            assert hud_env.grpc_target(host) == advertised
        with AdapterProcess(home) as adapter:
            adapter.ready()
    # Retain the existing legacy schema1 reader contract.
    record = json.loads(endpoint_file(home).read_text())
    record["schema"] = 1
    del record["grpc_target"]
    endpoint_file(home).write_text(json.dumps(record))
    assert hud_env.grpc_target(host) == "127.0.0.1:50051"

    monkeypatch.delenv("HUD_HOST", raising=False)
    record = endpoint_file(home).read_bytes()
    assert hud_env.adapter_endpoint()["url"] == f"http://{host}/mcp"
    endpoint_file(home).unlink()
    assert hud_env.adapter_endpoint()["url"] == "http://127.0.0.1:9090/mcp"
    endpoint_file(home).write_bytes(record)
    endpoint_file(home).chmod(0o600)
    other = psk_file(home).with_name("other.psk")
    other.write_text("fake-other-key")
    other.chmod(0o600)
    with pytest.raises(hud_env.HudEnvError, match="multiple"):
        hud_env.adapter_endpoint()
    monkeypatch.setenv("HUD_HOST", host)
    assert hud_env.adapter_endpoint()["url"] == f"http://{host}/mcp"
    other.unlink()
    monkeypatch.delenv("HUD_HOST")
    for invalid in [{}, {"schema": 1, "mcp_url": "http://wrong:9090/mcp", "psk_sha256": "0" * 64},
                    {"schema": 1, "mcp_url": f"http://{host}/mcp?secret=none", "psk_sha256": "0" * 64},
                    {"schema": 1, "mcp_url": "http://${HUD_HOST}:9090/mcp", "psk_sha256": "0" * 64},
                    *[{"schema": 2, "mcp_url": f"http://{host}/mcp", "psk_sha256": "0" * 64,
                       "grpc_target": target} for target in [12, "h", "user:pass@h:50051", "h:99999"]]]:
        endpoint_file(home).write_text(json.dumps(invalid))
        with pytest.raises(hud_env.HudEnvError):
            hud_env.adapter_endpoint()
    endpoint_file(home).write_bytes(record)
    endpoint_file(home).chmod(0o640)
    with pytest.raises(hud_env.HudEnvError, match="unsafe"):
        hud_env.adapter_endpoint()
    endpoint_file(home).chmod(0o600)
    endpoint_file(home).unlink()
    endpoint_file(home).symlink_to(home / "absent-record")
    with pytest.raises(hud_env.HudEnvError):
        hud_env.adapter_endpoint()
    endpoint_file(home).unlink()
    endpoint_file(home).write_bytes(record)
    endpoint_file(home).chmod(0o600)


def test_admin_sends_the_paired_psk_as_bearer(hud):
    host, home = hud
    pair(host, home)
    env = {**os.environ, "HOME": str(home), "HUD_HOST": host}
    result = subprocess.run(
        [sys.executable, str(SCRIPTS / "hud_admin.py"), "logs", "--tail", "5"],
        capture_output=True, text=True, env=env,
    )
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == {"path": "/admin/logs?tail=5"}


def test_admin_doctor_diagnostics_and_owned_process_deadlines(tmp_path, monkeypatch, capsys):
    # The doctor forks. Never start a background HTTP server in this test.
    # All transport is injected, including the host and synthetic pairing.
    host, home = "127.0.0.1:9090", tmp_path
    synthetic_pair = "ab" * 32
    monkeypatch.syspath_prepend(str(SCRIPTS))
    monkeypatch.setenv("HOME", str(home))
    import hud_admin as admin
    import hud_pair

    hud_pair.write_psk(psk_file(home), synthetic_pair)

    if (sys.platform != "linux" or not hasattr(os, "fork") or
            not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal")):
        monkeypatch.setattr(admin, "doctor_probe", lambda *_: pytest.fail("unsupported host performed a probe"))
        assert admin.main(["--host", host, "doctor"]) == 1
        unsupported = json.loads(capsys.readouterr().out)
        assert unsupported["reason"] == "deadline_unavailable"
        assert unsupported["action"] == admin.DOCTOR_HOST_ACTION
        return

    sha, marker = "a" * 40, "synthetic-private-doctor-detail"
    outcome = {}
    trace_path = home / "doctor-trace"
    trace_path.write_text("")
    births, signals = [], []
    fork, send_signal = admin.os.fork, admin.signal.pidfd_send_signal

    def record(value):
        with trace_path.open("a") as handle:
            handle.write(value + "\n")

    def fork_owned():
        pid = fork()
        if pid:
            births.append(pid)  # Startup gate keeps this child live until admitted.
        return pid

    def signal_owned(pidfd, sig):
        signals.append(sig)
        return send_signal(pidfd, sig)

    def blocked_c_call():
        # Do not let the parent start expiry until TERM is blocked. The
        # kernel wait has no natural completion to race with the supervisor.
        admin.signal.pthread_sigmask(admin.signal.SIG_BLOCK, {admin.signal.SIGTERM})
        os.write(blocked, b"B")
        admin.ctypes.CDLL(None).pause()

    monkeypatch.setattr(admin.os, "fork", fork_owned)
    monkeypatch.setattr(admin.signal, "pidfd_send_signal", signal_owned)

    def resolve(*args, **kwargs):
        record("dns")
        if outcome.get("block_dns"):
            blocked_c_call()
        if outcome.get("dns"):
            raise outcome["dns"]
        return [(admin.socket.AF_INET, admin.socket.SOCK_STREAM, 0, "", ("127.0.0.1", 9090))]

    class Connection:
        def __enter__(self):
            return self

        def __exit__(self, *_):
            return False

        def settimeout(self, seconds):
            assert seconds == admin.DOCTOR_LAYER_SECONDS

        def connect(self, address):
            record("tcp")
            assert address == ("127.0.0.1", 9090)
            if outcome.get("tcp"):
                raise outcome["tcp"]

    class Response:
        def __init__(self, payload):
            self.payload = payload

        def __enter__(self):
            return self

        def __exit__(self, *_):
            return False

        def read(self, limit):
            assert limit == 131073
            if outcome.get("block_read"):
                blocked_c_call()
            return json.dumps(self.payload).encode()

    class Opener:
        def open(self, request, timeout):
            assert request.get_method() == "GET" and request.data is None
            assert timeout == admin.DOCTOR_LAYER_SECONDS
            if request.full_url.endswith("/admin/status"):
                record("auth")
                assert request.full_url == f"http://{host}/admin/status"
                assert request.get_header("Authorization") == f"Bearer {synthetic_pair}"
                if outcome.get("block_http"):
                    blocked_c_call()
                if outcome.get("auth"):
                    raise admin.urllib.error.HTTPError(request.full_url, outcome["auth"], marker, {}, None)
                return Response({"sha": outcome.get("sha", sha), "agents": marker,
                                 "tailnet_inbound": {"state": outcome.get("firewall", "allowed"), "error": marker},
                                 **outcome.get("metadata", {})})
            assert request.get_header("Authorization") is None
            record("release")
            if outcome.get("release"):
                raise admin.urllib.error.HTTPError(request.full_url, outcome["release"], marker, {}, None)
            if request.full_url.endswith("/releases/tags/dev"):
                return Response({"tag_name": "dev", "draft": False, "target_commitish": "main", "assets": marker})
            if request.full_url.endswith("/git/ref/tags/dev"):
                return Response({"object": {"type": "tag", "sha": "b" * 40}})
            assert request.full_url == admin.DEV_API + "/git/tags/" + "b" * 40
            return Response({"object": {"type": "commit", "sha": outcome.get("latest", sha)}})

    monkeypatch.setattr(admin.socket, "getaddrinfo", resolve)
    monkeypatch.setattr(admin.socket, "socket", lambda *_: Connection())
    monkeypatch.setattr(admin.urllib.request, "build_opener", lambda handler: Opener())
    cases = [
        ({}, 0, "dev_commit", None, ["dns", "tcp", "auth", "release", "release", "release"]),
        ({"dns": admin.socket.gaierror(marker)}, 1, "dns", "resolution_failed", ["dns"]),
        ({"tcp": ConnectionRefusedError(marker)}, 1, "tcp", "connection_refused", ["dns", "tcp"]),
        ({"tcp": TimeoutError(marker)}, 1, "tcp", "deadline_exceeded", ["dns", "tcp"]),
        *[({"auth": code}, 1, "auth", reason, ["dns", "tcp", "auth"])
          for code, reason in [(401, "unauthenticated"), (403, "not_admin"), (500, "http_error")]],
        *[({"firewall": state}, 1, "firewall", state, ["dns", "tcp", "auth"])
          for state in ["blocked", "unknown", "not_applicable"]],
        ({"sha": "unknown"}, 1, "build", "unknown", ["dns", "tcp", "auth"]),
        ({"release": 403}, 1, "release", "http_error", ["dns", "tcp", "auth", "release"]),
        ({"latest": "main"}, 1, "release", "unknown", ["dns", "tcp", "auth", "release", "release", "release"]),
        ({"latest": "c" * 40}, 1, "build", "sha_mismatch", ["dns", "tcp", "auth", "release", "release", "release"]),
    ]
    for configured, code, layer, reason, expected in cases:
        outcome.clear()
        outcome.update(configured)
        trace_path.write_text("")
        assert admin.main(["--host", host, "doctor"]) == code
        captured = capsys.readouterr()
        observed = json.loads(captured.out)
        assert observed["layer"] == layer and observed.get("reason") == reason
        assert trace_path.read_text().splitlines() == expected and not captured.err
        assert marker not in captured.out and synthetic_pair not in captured.out
        if code:
            assert observed["action"]

    # Keep the existing owned-child probes, but pass real schema-shaped metadata
    # through their bounded whitelist. Legacy/malformed metadata never turns into
    # a healthy empty report, and later failures retain their original diagnosis.
    import copy
    metadata = {
        "holdings": {"state": "complete", "sources": {"scene": "available", "portals": "not_configured"},
                     "agents": [{"id": "first-agent", "surfaces": [
                         {"surface": "zone:subtitle", "kind": "zone", "phase": "scheduled",
                          "expires_in_ms": 2, "expiry_kind": "content", "count": 3}], "omitted_records": 0}],
                     "omitted_agents": 0, "omitted_records": 0, "omission_reasons": []},
        "warnings": {"state": "complete", "items": [
            {"source": "font", "code": "FONT_FAMILY_FALLBACK", "subject": "sans", "fallback": "IBM Plex Sans"}],
            "truncated": False, "omitted_events": 0, "omission_reasons": []},
    }
    for failure, code, layer, reason in [({}, 0, "dev_commit", None),
                                        ({"firewall": "blocked"}, 1, "firewall", "blocked"),
                                        ({"sha": "unknown"}, 1, "build", "unknown"),
                                        ({"release": 403}, 1, "release", "http_error")]:
        outcome.clear()
        outcome.update({"metadata": metadata, **failure})
        assert admin.main(["--host", host, "doctor"]) == code
        captured = capsys.readouterr()
        observed = json.loads(captured.out)
        assert observed["layer"] == layer and observed.get("reason") == reason
        diagnostic = observed["diagnostics"]
        assert diagnostic["state"] == "complete" and admin.valid_diagnostics(diagnostic)
        assert diagnostic["holdings"] == [{"agent": "first-agent", **metadata["holdings"]["agents"][0]["surfaces"][0]}]
        assert diagnostic["warnings"] == metadata["warnings"]["items"]
        assert len((json.dumps({"result": observed}) + "\n").encode()) <= 3072
        assert marker not in captured.out and synthetic_pair not in captured.out

    malformed = []
    for source, field, value in [
        ("holdings", "state", "healthy"), ("holdings", "omitted_records", -1),
        ("holdings", "omitted_records", True), ("holdings", "omitted_records", 2**80),
        ("holdings", "omitted_records", 1), ("holdings", "omitted_records", None),
        ("warnings", "omitted_events", 1), ("warnings", "truncated", True),
    ]:
        bad = copy.deepcopy(metadata)
        bad[source][field] = value
        malformed.append(bad)
    for bad in [copy.deepcopy(metadata) for _ in range(4)]:
        malformed.append(bad)
    malformed[-4]["holdings"]["sources"]["scene"] = "busy"
    malformed[-3]["holdings"]["agents"][0]["surfaces"][0]["content"] = marker
    malformed[-2]["warnings"]["items"][0]["subject"] = marker + "/private-path"
    malformed[-1]["holdings"]["agents"][0]["surfaces"][0]["count"] = []
    for bad in malformed:
        outcome.clear()
        outcome.update(metadata=bad, firewall="blocked")
        assert admin.main(["--host", host, "doctor"]) == 1
        captured = capsys.readouterr()
        observed = json.loads(captured.out)
        assert observed["layer"] == "firewall" and observed["reason"] == "blocked"
        assert observed["diagnostics"] == admin.unavailable_diagnostics("malformed")
        assert marker not in captured.out and synthetic_pair not in captured.out

    for state in ["pending", "unavailable"]:
        changed = copy.deepcopy(metadata)
        changed["warnings"].update(state=state, items=[])
        diagnostic = admin.project_diagnostics(changed)
        assert diagnostic["state"] == "partial" and state in diagnostic["reasons"]
        assert diagnostic["omitted_warning_events"] == (None if state == "unavailable" else 0)
        assert admin.valid_diagnostics(diagnostic)
    changed = copy.deepcopy(metadata)
    changed["holdings"].update(state="partial", sources={"scene": "busy", "portals": "available"},
                               agents=[], omitted_agents=None, omitted_records=None, omission_reasons=["busy"])
    assert admin.project_diagnostics(changed)["omitted_records"] is None
    assert admin.project_diagnostics({}) == admin.unavailable_diagnostics("unavailable")

    # Whole original addresses, escaped JSON bytes, aggregation counts and exact
    # bounded owner omissions survive both cardinality and final envelope trims.
    crowded = copy.deepcopy(metadata)
    crowded["holdings"]["agents"] = [
        {"id": chr(1) * 125 + f"{i:03}", "surfaces": [
            {"surface": "zone:" + chr(2) * 248 + f"{i:03}", "kind": "zone", "phase": "active",
             "expires_in_ms": None, "expiry_kind": "until_clear", "count": 2}], "omitted_records": 0}
        for i in range(12)]
    crowded["holdings"].update(state="partial", omitted_agents=1, omitted_records=5, omission_reasons=["cardinality"])
    crowded["warnings"].update(items=[
        {"source": "widget_bundle", "code": "WIDGET_BUNDLE_ROOT_UNREADABLE", "subject": f"root:{i}", "fallback": None}
        for i in range(6)], truncated=True, omitted_events=7, omission_reasons=["cardinality"])
    outcome.clear()
    outcome.update(metadata=crowded)
    assert admin.main(["--host", host, "doctor"]) == 0
    captured = capsys.readouterr()
    observed = json.loads(captured.out)
    diagnostic = observed["diagnostics"]
    assert admin.valid_diagnostics(diagnostic)
    assert len((json.dumps({"result": observed}) + "\n").encode()) <= 3072
    assert len(diagnostic["holdings"]) <= 8 and len(diagnostic["warnings"]) <= 4
    assert diagnostic["omitted_records"] + sum(row["count"] for row in diagnostic["holdings"]) == 29
    assert diagnostic["omitted_agents"] + len(diagnostic["holdings"]) == 13
    assert diagnostic["omitted_warning_events"] + len(diagnostic["warnings"]) == 13
    assert "bytes" in diagnostic["reasons"] and "cardinality" in diagnostic["reasons"]
    for row in diagnostic["holdings"]:
        assert row["surface"] in {agent["surfaces"][0]["surface"] for agent in crowded["holdings"]["agents"]}
    forged = {**diagnostic, "state": "complete"}
    assert not admin.valid_diagnostics(forged)
    # Bounded upstream counters may already be saturated. Trimming must not
    # produce an invalid integer that replaces the original primary failure.
    maximal = copy.deepcopy(crowded)
    maximal["holdings"].update(omitted_agents=2**64-1, omitted_records=2**64-1)
    maximal["warnings"]["omitted_events"] = 2**64-1
    outcome.clear()
    outcome.update(metadata=maximal, firewall="blocked")
    assert admin.main(["--host", host, "doctor"]) == 1
    observed = json.loads(capsys.readouterr().out)
    assert observed["layer"] == "firewall" and observed["reason"] == "blocked"
    assert admin.valid_diagnostics(observed["diagnostics"])
    assert all(observed["diagnostics"][key] == 2**64-1 for key in
               ("omitted_agents", "omitted_records", "omitted_warning_events"))

    # Invalid nested metadata must not bypass the parent whitelist by naming
    # one of the supervisor's own failure reasons before validation completes.
    with monkeypatch.context() as child_patch:
        child_patch.setattr(admin, "doctor_probe", lambda *_: {
            "ok": False, "layer": "endpoint", "reason": "cleanup_failed",
            "action": admin.DOCTOR_ACTIONS["endpoint"], "diagnostics": {"content": marker},
        })
        assert admin.main(["--host", host, "doctor"]) == 1
        captured = capsys.readouterr()
        rejected = json.loads(captured.out)
        assert rejected["reason"] == "unknown" and "diagnostics" not in rejected
        assert marker not in captured.out

    # Real C blocking cannot defer the parent's deadline. Prove no later layer,
    # TERM/KILL fallback and actual child reaping for DNS and HTTP open/read.
    from types import SimpleNamespace

    def fork_blocked_probe():
        nonlocal pinned
        pid = fork_owned()
        if pid:
            # The child is still behind the startup gate. Retain our own
            # handle even if the supervisor closes its pidfd without KILL.
            pinned = pid, os.pidfd_open(pid)
        return pid

    def supervisor_wait(read, write, error, timeout):
        waits.append((tuple(signals), timeout))
        if len(waits) == 1:
            # All phase notices are in the production pipe. Charge the
            # parent for 250 ms of scheduling delay before it reads them.
            assert select.select([ready], [], [], 5)[0] and os.read(ready, 1) == b"B"
            clock[0] += 0.25
        elif signal.SIGKILL not in signals:
            # Advance the layer and TERM deadlines while the child is
            # still blocked. Neither descriptor can be ready yet.
            clock[0] += timeout
            return select.select(read, write, error, 0)
        return select.select(read, write, error, 5)

    for fault, layer, expected in [("block_dns", "dns", ["dns"]),
                                   ("block_http", "auth", ["dns", "tcp", "auth"]),
                                   ("block_read", "auth", ["dns", "tcp", "auth"])]:
        outcome.clear()
        outcome[fault] = True
        trace_path.write_text("")
        signals.clear()
        ready, blocked = os.pipe()
        clock, waits = [100.0], []
        pinned = None
        try:
            with monkeypatch.context() as patch:
                patch.setattr(admin.os, "fork", fork_blocked_probe)
                patch.setattr(admin, "time", SimpleNamespace(monotonic=lambda: clock[0]))
                patch.setattr(admin, "select", SimpleNamespace(select=supervisor_wait))
                assert admin.main(["--host", host, "doctor"]) == 1
            assert waits == [((), 5), ((), 4.75), ((signal.SIGTERM,), 0.2),
                             ((signal.SIGTERM, signal.SIGKILL), 0.2)]
            observed = json.loads(capsys.readouterr().out)
            assert observed["layer"] == layer and observed["reason"] == "deadline_exceeded"
            assert trace_path.read_text().splitlines() == expected
            assert signals == [signal.SIGTERM, signal.SIGKILL]
            # Require the supervisor itself to reap before fixture cleanup.
            assert pinned is not None
            with pytest.raises(ChildProcessError):
                os.waitpid(pinned[0], os.WNOHANG)
        finally:
            os.close(ready)
            os.close(blocked)
            if pinned is not None:
                pid, pidfd = pinned
                try:
                    if os.waitpid(pid, os.WNOHANG)[0] == 0:
                        send_signal(pidfd, signal.SIGKILL)
                        assert select.select([pidfd], [], [], 5)[0], "blocked probe stayed live"
                        os.waitpid(pid, 0)
                except ChildProcessError:
                    pass  # Already reaped by the supervisor.
                finally:
                    os.close(pidfd)
    for pid in births:
        with pytest.raises(ChildProcessError):
            os.waitpid(pid, os.WNOHANG)  # Already reaped, never left as a zombie.

    # An unavailable kernel API must never admit the child to key/network work.
    trace_path.write_text("")
    signals.clear()
    open_pidfd = admin.os.pidfd_open

    def unavailable_pidfd(_):
        raise OSError("synthetic unavailable pidfd")

    monkeypatch.setattr(admin.os, "pidfd_open", unavailable_pidfd)
    assert admin.main(["--host", host, "doctor"]) == 1
    unavailable = json.loads(capsys.readouterr().out)
    assert unavailable["reason"] == "deadline_unavailable"
    assert not trace_path.read_text() and not signals
    with pytest.raises(ChildProcessError):
        os.waitpid(births[-1], os.WNOHANG)
    monkeypatch.setattr(admin.os, "pidfd_open", open_pidfd)

    trace_path.write_text("")
    before = len(births)
    monkeypatch.delattr(admin.os, "pidfd_open")
    assert admin.main(["--host", host, "doctor"]) == 1
    unsupported = json.loads(capsys.readouterr().out)
    assert unsupported["reason"] == "deadline_unavailable"
    assert unsupported["action"] == "Run doctor from a Linux/WSL agent host with owned-process deadline support; no network probe was performed."
    assert len(births) == before and not trace_path.read_text()


def test_pair_creates_a_private_dir_and_ignores_planted_files(hud):
    host, home = hud
    victim = home / "victim"
    victim.write_text("keep")
    config = psk_file(home).parent
    config.mkdir(parents=True, mode=0o755)
    config.chmod(0o755)
    (config / "127.0.0.1.psk.tmp").symlink_to(victim)  # the old fixed tmp name
    (config / "127.0.0.1.psk").symlink_to(victim)  # replaced, not followed
    assert pair(host, home).returncode == 0
    assert victim.read_text() == "keep"
    assert stat.S_IMODE(config.stat().st_mode) == 0o700
    assert not psk_file(home).is_symlink()
    assert stat.S_IMODE(psk_file(home).stat().st_mode) == 0o600


def test_load_psk_refuses_a_group_or_world_readable_file(hud, monkeypatch):
    host, home = hud
    monkeypatch.syspath_prepend(str(SCRIPTS))
    monkeypatch.setenv("HOME", str(home))
    import hud_env

    pair(host, home)
    psk_file(home).chmod(0o640)
    with pytest.raises(hud_env.HudEnvError, match="mode 640") as refused:
        hud_env.load_psk("127.0.0.1")
    assert psk_file(home).read_text().strip() not in str(refused.value)

    with AdapterProcess(home, host=host) as adapter:
        adapter.send("initialize", 1, {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}})
        assert adapter.receive()["error"]["code"] == -32603
    assert not FakeHud.requests
    assert psk_file(home).read_text().strip() not in adapter.stderr
    psk_file(home).chmod(0o600)
    FakeHud.modes[45] = "redirect"
    with AdapterProcess(home) as adapter:
        adapter.ready()
        adapter.send("ping", 45)
        assert adapter.receive()["error"]["code"] == -32603
    assert sum(r["body"].get("id") == 45 for r in FakeHud.requests) == 1
    assert FakeHud.last_psk not in adapter.stderr
    FakeHud.modes[46] = "escaped_key"
    with AdapterProcess(home) as adapter:
        adapter.ready()
        adapter.send("ping", 46)
        rejected = adapter.receive()
        assert rejected["id"] == 46 and rejected["error"]["code"] == -32603
        assert FakeHud.last_psk not in json.dumps(rejected) + adapter.buffer.decode()
    assert FakeHud.last_psk not in adapter.stderr


def test_adapter_is_ready_on_the_initialized_notice_without_a_hud_request(hud):
    """The notice is consumed locally: a HUD that fails or stalls it cannot
    wedge the session, and requests after it go straight to the HUD."""
    host, home = hud
    pair_for_adapter(host, home)
    # Any notice that did reach the fake HUD would hang (id None is its key).
    FakeHud.modes[None] = "hold"
    with AdapterProcess(home) as adapter:
        adapter.ready()  # tools after the notice answer at once
        adapter.send("tools/list", "listed")
        assert len(adapter.receive()["result"]["tools"]) == 5
        adapter.send("tools/call", "called", {"name": "hud_input", "arguments": {"wait_ms": 0}})
        assert adapter.receive()["id"] == "called"
        # A repeated notice changes nothing.
        adapter.send("notifications/initialized")
        adapter.send("ping", "after-repeat")
        assert adapter.receive() == {"jsonrpc": "2.0", "id": "after-repeat", "result": {}}
    assert not any(r["body"].get("method", "").startswith("notifications/") for r in FakeHud.requests)

    # Before initialize succeeded the notice is ignored, and requests are
    # refused without a worker or HUD request.
    previous = len(FakeHud.requests)
    with AdapterProcess(home) as adapter:
        adapter.send("notifications/initialized")
        adapter.send("tools/list", "early")
        assert adapter.receive() == {"jsonrpc": "2.0", "id": "early",
                                     "error": {"code": -32603, "message": NOT_READY}}
        assert not owned_children(adapter.process.pid)
        adapter.send("initialize", 1, {"protocolVersion": "2025-06-18", "capabilities": {},
                                       "clientInfo": {"name": "fixture", "version": "1"}})
        assert adapter.receive()["result"]["protocolVersion"] == "2025-06-18"
        adapter.send("tools/list", "before-notice")
        assert adapter.receive()["error"]["message"] == NOT_READY
    assert [r["body"]["method"] for r in FakeHud.requests[previous:]] == ["initialize"]

    # A fifth concurrent request still gets the capacity refusal.
    FakeHud.release = threading.Event()
    for n in range(4):
        FakeHud.modes[f"held-{n}"] = "hold"
    with AdapterProcess(home) as adapter:
        adapter.ready()
        for n in range(4):
            adapter.send("tools/list", f"held-{n}")
        for n in range(4):
            wait_request(f"held-{n}")
        adapter.send("tools/list", "fifth")
        assert adapter.receive() == {"jsonrpc": "2.0", "id": "fifth",
                                     "error": {"code": -32603, "message": "HUD request deadline or capacity exceeded"}}
        FakeHud.release.set()
        assert sorted(adapter.receive()["id"] for _ in range(4)) == [f"held-{n}" for n in range(4)]


def test_owned_children_distinguishes_exit_reuse_and_permission_denial(monkeypatch, tmp_path):
    from types import SimpleNamespace

    # Controlled proc observations; no real PID reuse or permission changes.
    parent, gone, sibling = 9_000_001, 9_000_002, 9_000_003
    children_path = Path(f"/proc/{parent}/task/{parent}/children")
    gone_path, sibling_path = Path(f"/proc/{gone}/stat"), Path(f"/proc/{sibling}/stat")
    identity = {"start": "123", "state": "S", "parent": parent}
    read_text = Path.read_text
    outcomes = {}

    def proc_stat(pid, state="S", start="123", owner=parent):
        fields = [state, str(owner), *["0"] * 17, start]
        return f"{pid} (fixture worker) " + " ".join(fields)

    def proc_read(path, *args, **kwargs):
        if path not in outcomes:
            return read_text(path, *args, **kwargs)
        outcome = outcomes[path]
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    with monkeypatch.context() as patch:
        patch.setattr(Path, "read_text", proc_read)
        for error, number in [(FileNotFoundError, 2), (ProcessLookupError, 3)]:
            outcomes.clear()
            outcomes[children_path] = error(number, "fixture process disappeared")
            assert owned_children(parent) == {}
            outcomes.update({children_path: f"{gone} {sibling}",
                             gone_path: error(number, "fixture child disappeared"),
                             sibling_path: proc_stat(sibling)})
            assert owned_children(parent) == {sibling: identity}
            assert not child_live(gone, identity)
        for denied in [children_path, gone_path, sibling_path]:
            outcomes.clear()
            outcomes.update({children_path: f"{gone} {sibling}",
                             gone_path: proc_stat(gone), sibling_path: proc_stat(sibling)})
            outcomes[denied] = PermissionError(13, "fixture permission denied")
            with pytest.raises(PermissionError):
                owned_children(parent) if denied != sibling_path else child_live(sibling, identity)
        # Adoption alone does not establish exit, even if the worker stopped.
        for state in ("R", "S", "D", "T", "?"):
            outcomes[gone_path] = proc_stat(gone, state=state, owner=1)
            assert child_live(gone, identity), state
        outcomes[gone_path] = proc_stat(gone, start="456")
        assert not child_live(gone, identity)
        # The final two checks can straddle the kernel's Z -> X transition.
        for state in ("Z", "X", "x"):
            outcomes[gone_path] = proc_stat(gone, state=state, owner=1)
            assert not child_live(gone, identity), state

        # /proc/.../children may omit a child from a later read during exit.
        adapter = AdapterProcess.__new__(AdapterProcess)
        adapter.home, adapter.process, adapter.children = tmp_path, SimpleNamespace(pid=parent), {}
        outcomes.update({children_path: str(gone), gone_path: proc_stat(gone)})
        held = adapter.sample()
        assert child_live(gone, held[gone])
        outcomes[children_path] = ""
        assert adapter.sample() == {}
        assert adapter.children == held == {gone: identity}


def test_mcp_headers_needs_a_bare_host(paired_home):
    env = {**os.environ, "HOME": str(paired_home), "HUD_HOST": "127.0.0.1"}
    run = lambda e: subprocess.run(  # noqa: E731
        [sys.executable, str(SCRIPTS / "hud_env.py"), "mcp-headers"], capture_output=True, text=True, env=e
    )
    assert json.loads(run(env).stdout)["Authorization"].startswith("Bearer ")
    bad = run({**env, "HUD_HOST": "127.0.0.1:9090"})
    assert bad.returncode == 1 and "bare host" in bad.stderr and not bad.stdout


def test_adapter_deadlines_charge_parsing_and_distinguish_startup_from_input(monkeypatch):
    # Execute the production admission/reaping clock, without waiting out 60s
    # or giving established hud_input the startup cap.
    import runpy
    from types import SimpleNamespace
    from unittest.mock import Mock

    module = runpy.run_path(str(SCRIPTS / "hud_mcp_stdio.py"), run_name="deadline_fixture")
    assert module["INITIALIZE_SECONDS"] == 3.0 and module["REQUEST_SECONDS"] == 60.0
    client = module["Adapter"].__new__(module["Adapter"])
    client.__dict__.update(endpoint={}, selector=Mock(), tasks=[], output=bytearray(),
                           output_registered=False, initialized=True,
                           protocol="2025-06-18", initializing=False, stop=False, fatal=False)
    process = SimpleNamespace(pid=99, stdin=Mock(), stdout=Mock(), poll=lambda: None)
    clock = [100.0]
    with monkeypatch.context() as patch:
        patch.setattr(module["time"], "monotonic", lambda: clock[0])
        popen = Mock(return_value=process)
        patch.setattr(module["subprocess"], "Popen", popen)
        patch.setattr(module["os"], "pidfd_open", lambda pid: 99)
        patch.setattr(module["os"], "set_blocking", lambda *a: None)
        send_signal = Mock()
        patch.setattr(module["signal"], "pidfd_send_signal", send_signal)
        request = {"jsonrpc": "2.0", "id": "clock-input", "method": "tools/call",
                   "params": {"name": "hud_input", "arguments": {"wait_ms": 30000}}}
        client.admit(request)
        task = client.tasks[0]
        assert task.deadline == float(popen.call_args.args[0][-1]) == 160.0
        clock[0] = 159.999
        assert client.reap() and not task.cancelled and not client.output
        send_signal.assert_not_called()
        clock[0] = 160.0
        assert client.reap() and task.cancelled and task.abort_phase == "term"
        expired = json.loads(client.output)
        assert expired["id"] == "clock-input" and "deadline exceeded" in expired["error"]["message"]
        send_signal.assert_called_once_with(99, signal.SIGTERM)

        client.tasks.clear()
        client.output.clear()
        client.protocol = None
        client.initialized = False
        clock[0] = 300.0
        client.input = bytearray(b'{"jsonrpc":"2.0","id":"clock-init","method":"initialize"}\n')
        original_loads = module["json"].loads

        def delayed_parse(*a, **kw):
            clock[0] = 301.5
            return original_loads(*a, **kw)

        patch.setattr(module["json"], "loads", delayed_parse)
        client.frames()
        # Both adapter and worker charge the same pre-parse deadline.
        assert client.tasks[0].deadline == float(popen.call_args.args[0][-1]) == 303.0
        patch.setattr(module["json"], "loads", original_loads)
        clock[0] = 302.999
        client.admit({"jsonrpc": "2.0", "method": "notifications/cancelled",
                      "params": {"requestId": "clock-init"}})
        assert client.reap() and not client.tasks[0].cancelled
        assert not client.output and client.initializing
        clock[0] = 303.0
        assert client.reap() and client.tasks[0].cancelled
        assert "phase unavailable" in json.loads(client.output)["error"]["message"]


def test_initialize_worker_failure_categories_hide_private_details(hud, paired_home):
    host, home = hud[0], paired_home
    # Controlled worker failures execute the actual key/network/error path in
    # private subprocesses. Exception details must never become MCP output.
    endpoint = {"host": "127.0.0.1", "url": f"http://{host}/mcp", "explicit": True}
    # A premature alarm or read timeout would produce the same error as a
    # held initialize. Observe the real timer and HTTP constructor after
    # charging 250 ms for startup and another 1.25 s for worker setup.
    worker_code = """
import http.client, os, signal, sys
from types import SimpleNamespace
from unittest.mock import Mock
sys.path.insert(0, sys.argv[1])
import hud_mcp_stdio as adapter
ticks = iter((100.25, 101.5))
adapter.time = SimpleNamespace(monotonic=lambda: next(ticks))
{injection}
signal.setitimer = Mock(wraps=signal.setitimer)
http.client.HTTPConnection = Mock(wraps=http.client.HTTPConnection)
rc = adapter.worker(os.getppid(), 103.0)
signal.setitimer.assert_called_once_with(signal.ITIMER_REAL, 2.75)
assert http.client.HTTPConnection.call_args.kwargs["timeout"] == 1.5
raise SystemExit(rc)
"""
    for layer, injection in [
        ("DNS", "import socket; socket.getaddrinfo=lambda *a,**kw: (_ for _ in ()).throw(socket.gaierror(-3,'PRIVATE_FAILURE_SENTINEL'))"),
        ("TCP", "import http.client; http.client.HTTPConnection.connect=lambda s: (_ for _ in ()).throw(ConnectionRefusedError('PRIVATE_FAILURE_SENTINEL'))"),
        ("TCP", "import http.client; http.client.HTTPConnection.connect=lambda s: (_ for _ in ()).throw(TimeoutError('PRIVATE_FAILURE_SENTINEL'))"),
        ("response/read", "import http.client; http.client.HTTPConnection.getresponse=lambda s: (_ for _ in ()).throw(TimeoutError('PRIVATE_FAILURE_SENTINEL'))"),
    ]:
        job = {"request": {"jsonrpc": "2.0", "id": "controlled-" + layer, "method": "initialize"},
               "endpoint": endpoint, "protocol": None}
        result = subprocess.run([sys.executable, "-c", worker_code.format(injection=injection),
                                 str(SCRIPTS)], input=json.dumps(job), capture_output=True,
                                text=True, env={**os.environ, "HOME": str(home)}, timeout=5)
        assert result.returncode == 0 and not result.stderr
        refused = json.loads(result.stdout)["response"]
        assert refused["id"] == job["request"]["id"] and refused["error"]["code"] == -32603
        assert refused["error"]["message"] == f"HUD initialize {layer} " + ("lookup failed" if layer == "DNS" else "failed")
        assert "PRIVATE_FAILURE_SENTINEL" not in result.stdout and FakeHud.last_psk not in result.stdout


def test_initialize_rejects_upstream_and_local_auth_failures(paired_home, monkeypatch):
    home = paired_home
    original_reply = FakeHud.reply
    for status in (401, 403):
        request_id = f"initialize-auth-{status}"

        def auth_reply(self, code, payload, headers=None):
            if isinstance(payload, dict) and payload.get("id") == request_id:
                return original_reply(self, status, {"code": "UNAUTHORIZED"})
            return original_reply(self, code, payload, headers)

        with monkeypatch.context() as patch:
            patch.setattr(FakeHud, "reply", auth_reply)
            with AdapterProcess(home) as adapter:
                adapter.send("initialize", request_id)
                refused = adapter.receive()
                assert refused["id"] == request_id and refused["error"]["message"] == "HUD initialize auth failed"
                adapter.send("ping", "after-" + request_id)
                assert adapter.receive()["error"]["message"] == NOT_READY
        assert sum(r["body"].get("id") == request_id for r in FakeHud.requests) == 1
        assert FakeHud.last_psk not in adapter.stderr

    try:
        psk_file(home).write_text("invalid\nselected-key\n")
        previous = len(FakeHud.requests)
        with AdapterProcess(home) as adapter:
            adapter.send("initialize", "local-auth-refusal")
            refused = adapter.receive()
            assert refused["id"] == "local-auth-refusal" and refused["error"]["message"] == "HUD initialize auth failed"
        assert len(FakeHud.requests) == previous and FakeHud.last_psk not in adapter.stderr
    finally:
        psk_file(home).write_text(FakeHud.last_psk)


def test_initialize_tcp_refused(paired_home):
    # Keep the loopback port bound without listening throughout the attempt.
    # No external routing, ambient firewall or free-port race.
    with socket.socket() as bound:
        bound.bind(("127.0.0.1", 0))
        host = f"127.0.0.1:{bound.getsockname()[1]}"
        with AdapterProcess(paired_home, host=host) as adapter:
            adapter.send("initialize", "refused-init")
            refused = adapter.receive(timeout=5.5)
            assert refused["id"] == "refused-init" and refused["error"]["code"] == -32603
            assert refused["error"]["message"] == "HUD initialize TCP failed"
            assert adapter.stop() == 0 and FakeHud.last_psk not in adapter.stderr


def test_held_initialize_obeys_deadline_and_reaps_worker(paired_home):
    home = paired_home
    FakeHud.modes["initialize-held"] = "hold"
    with AdapterProcess(home) as adapter:
        adapter.send("initialize", "initialize-held")
        wait_request("initialize-held")
        held = adapter.sample()
        assert len(held) == 1
        adapter.send("notifications/cancelled", params={"requestId": "initialize-held"})
        refused = adapter.receive(timeout=6)
        assert refused["id"] == "initialize-held" and refused["error"]["code"] == -32603
        message = refused["error"]["message"]
        assert message == "HUD initialize response/read failed" or ("deadline" in message and "phase unavailable" in message)
        assert not FakeHud.release.is_set()
        adapter.send("ping", "after-held-init")
        assert adapter.receive()["error"]["message"] == NOT_READY
        assert adapter.stop() == 0
        assert all(not Path(f"/proc/{pid}").exists() for pid in held)
    assert sum(r["body"].get("id") == "initialize-held" for r in FakeHud.requests) == 1
    assert FakeHud.last_psk not in adapter.stderr


def test_adapter_allows_ping_and_cancels_held_input(paired_home):
    with AdapterProcess(paired_home) as adapter:
        initialize = adapter.ready()
        assert initialize["result"]["protocolVersion"] == "2025-06-18"
        assert initialize["result"]["instructions"] == "upstream sentinel"
        assert FakeHud.requests[-1]["protocol"] == "2025-06-18"
        adapter.send("tools/call", "unicode", {"name": "hud_input", "arguments": {"wait_ms": 0}})
        returned = adapter.receive()
        assert returned["id"] == "unicode" and returned["result"]["isError"] is True
        assert json.loads(returned["result"]["content"][0]["text"]) == {"code": "FIXTURE", "hint": "雪"}
        FakeHud.modes[10] = "hold"
        adapter.send("tools/call", 10, {"name": "hud_input", "arguments": {"wait_ms": 30000}})
        wait_request(10)
        adapter.sample()
        held = dict(adapter.children)
        adapter.send("ping", 11)
        assert adapter.receive()["id"] == 11  # Completes BEFORE releasing real held HTTP.
        adapter.send("notifications/cancelled", params={"requestId": 11})
        adapter.send("notifications/cancelled", params={"requestId": "unknown"})
        adapter.send("notifications/cancelled", params={"requestId": 10})
        FakeHud.release.set()
        adapter.send("ping", 12)
        assert adapter.receive()["id"] == 12  # No cancelled10 or notification stdout.
        assert held and all(not child_live(pid, identity) for pid, identity in held.items())


def test_adapter_eof_reaps_four_workers_with_one_cleanup_budget(paired_home):
    home = paired_home
    for request_id in [20, 21, 22, 23]:
        FakeHud.modes[request_id] = "hold"
    with AdapterProcess(home) as adapter:
        adapter.ready()
        for request_id in [20, 21, 22, 23]:
            adapter.send("tools/call", request_id, {"name": "hud_input", "arguments": {"wait_ms": 30000}})
            wait_request(request_id)
        four = adapter.sample()
        assert len(four) == 4
        adapter.send("ping", 24)
        assert adapter.receive()["id"] == 24 and not any(r["body"].get("id") == 24 for r in FakeHud.requests)
        assert adapter.stop() == 0  # EOF aborts all four with ONE global cleanup budget.
        assert not FakeHud.release.is_set()
        assert all(not Path(f"/proc/{pid}").exists() for pid in four)
    FakeHud.release.set()


@pytest.mark.parametrize("sig", [signal.SIGTERM, signal.SIGINT, signal.SIGKILL])
def test_adapter_signal_stops_owned_workers(paired_home, sig):
    request_id = 50
    FakeHud.modes[request_id] = "hold"
    with AdapterProcess(paired_home) as adapter:
        adapter.ready()
        adapter.send("tools/call", request_id, {"name": "hud_input", "arguments": {"wait_ms": 30000}})
        wait_request(request_id)
        children = adapter.sample()
        assert children
        code = adapter.stop(sig)
        assert code == (-signal.SIGKILL if sig == signal.SIGKILL else 0)
        assert not FakeHud.release.is_set()
        assert all(not child_live(pid, identity) for pid, identity in children.items())
        # SIGKILL leaves reaping to the worker's new parent.
        if sig != signal.SIGKILL:
            assert all(not Path(f"/proc/{pid}").exists() for pid in children)


def test_adapter_trickling_response_obeys_absolute_deadline(paired_home):
    home = paired_home
    FakeHud.modes[60] = "trickle"
    # Production 60s admission/expiry is exercised by the clock test.
    # Let normal readiness finish before shortening the private request budget.
    with AdapterProcess(home, short=0.3) as adapter:
        adapter.ready()
        adapter.enable_short_request_deadline()
        adapter.send("ping", 60)
        wait_request(60)
        adapter.sample()
        result = adapter.receive(timeout=3)
        assert result["id"] == 60 and result["error"]["code"] == -32603
    assert sum(r["body"].get("id") == 60 for r in FakeHud.requests) == 1
    FakeHud.release.set()


def test_adapter_exits_on_undrained_or_closed_output(paired_home):
    home = paired_home
    FakeHud.modes[70] = "large"
    with AdapterProcess(home, stall=0.2) as adapter:
        adapter.ready()
        adapter.send("ping", 70)
        wait_request(70)
        assert adapter.process.wait(timeout=3) == 1  # Undrained stdout cannot block forever.
    assert FakeHud.last_psk not in adapter.stderr
    FakeHud.release = threading.Event()
    FakeHud.modes[71] = "hold"
    with AdapterProcess(home) as adapter:
        adapter.ready()
        adapter.send("ping", 71)
        wait_request(71)
        adapter.sample()
        adapter.process.stdout.close()
        FakeHud.release.set()
        assert adapter.process.wait(timeout=3) == 1
    assert FakeHud.last_psk not in adapter.stderr


def test_adapter_wire_rejects_invalid_ids_and_nonfinite_parameters(paired_home):
    home = paired_home
    # Raw wire input and a decimal-based receiver are independent of the adapter's
    # float parser. On uncorrected production the first response contains Infinity,
    # which must be a causal AssertionError rather than an uncaught parse exception.
    with AdapterProcess(home) as adapter:
        previous = len(FakeHud.requests)
        adapter.send("", raw=b'{"jsonrpc":"2.0","id":1e309,"method":"ping"}')
        refused = adapter.receive(strict=True)
        assert refused["id"] is None and refused["error"]["code"] == -32603
        assert len(FakeHud.requests) == previous
        for invalid_id in [b"-1e309", b"1.5", b"1.0", b"true", b"null"]:
            adapter.send("", raw=b'{"jsonrpc":"2.0","id":' + invalid_id + b',"method":"ping"}')
            refused = adapter.receive(strict=True)
            assert refused["id"] is None and refused["error"]["code"] == -32603
            assert len(FakeHud.requests) == previous
        adapter.ready()
        for request_id, raw in [
            ("overflow-params", b'{"jsonrpc":"2.0","id":"overflow-params","method":"ping","params":{"nested":[{"value":1e309}]}}'),
            (100, b'{"jsonrpc":"2.0","id":100,"method":"ping","params":{"value":-1e309}}'),
        ]:
            previous = len(FakeHud.requests)
            adapter.send("", raw=raw)
            refused = adapter.receive(strict=True)
            assert refused["id"] == request_id and refused["error"]["code"] == -32603
            assert len(FakeHud.requests) == previous
            adapter.send("ping", "recovered-" + str(request_id))
            assert adapter.receive(strict=True)["result"] == {}
        for token in [b"NaN", b"Infinity", b"-Infinity"]:
            previous = len(FakeHud.requests)
            adapter.send("", raw=b'{"jsonrpc":"2.0","id":"invalid-token","method":"ping","params":{"value":' + token + b'}}')
            refused = adapter.receive(strict=True)
            assert refused["id"] is None and refused["error"]["code"] == -32603
            assert len(FakeHud.requests) == previous
        finite = {"nested": [0.125, -0.25, 1e-10, True, "Infinity is ordinary text"]}
        adapter.send("ping", "finite-parameters", finite)
        assert adapter.receive(strict=True) == {"jsonrpc": "2.0", "id": "finite-parameters", "result": {}}
        assert FakeHud.requests[-1]["body"]["params"] == finite and FakeHud.requests[-1]["authorized"]


def test_invalid_cancellation_ids_cannot_alias_a_live_integer_id(paired_home):
    with AdapterProcess(paired_home) as adapter:
        adapter.ready()
        FakeHud.modes[1] = "hold"  # Reuse a completed integer ID; bool/float must not alias it.
        with FakeHud.condition:
            FakeHud.entered.pop(1, None)
        previous = len(FakeHud.requests)
        adapter.send("ping", 1)
        wait_request(1)
        held = owned_children(adapter.process.pid)
        assert len(held) == 1
        for invalid_cancel in [1.0, 1.5, True, None]:
            adapter.send("notifications/cancelled", params={"requestId": invalid_cancel})
        adapter.send("ping", "control-after-invalid-cancel")
        assert adapter.receive(strict=True)["id"] == "control-after-invalid-cancel"
        assert all(child_live(pid, identity) for pid, identity in held.items())
        before_overflow_cancel = len(FakeHud.requests)
        adapter.send("", raw=b'{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1e309}}')
        refused = adapter.receive(strict=True)
        assert refused["id"] is None and refused["error"]["code"] == -32603
        assert len(FakeHud.requests) == before_overflow_cancel
        adapter.send("ping", "control-after-overflow-cancel")
        assert adapter.receive(strict=True)["result"] == {}
        assert all(child_live(pid, identity) for pid, identity in held.items())
        FakeHud.release.set()
        assert adapter.receive(strict=True) == {"jsonrpc": "2.0", "id": 1, "result": {}}
        assert sum(r["body"].get("id") == 1 for r in FakeHud.requests[previous:]) == 1


def test_adapter_wire_rejects_invalid_upstream_numbers_and_recovers(paired_home):
    with AdapterProcess(paired_home) as adapter:
        adapter.ready()
        for request_id, mode in enumerate([
            "raw-overflow", "raw-nan", "raw-infinity", "raw-negative-infinity", "raw-float-id"
        ], start=1010):
            FakeHud.modes[request_id] = mode
            previous = len(FakeHud.requests)
            adapter.send("ping", request_id)
            refused = adapter.receive(strict=True)
            assert refused["id"] == request_id and refused["error"]["code"] == -32603
            assert len(FakeHud.requests) == previous + 1 and FakeHud.requests[-1]["authorized"]
            assert FakeHud.requests[-1]["body"]["id"] == request_id
            adapter.send("ping", "recovered-upstream-" + str(request_id))
            assert adapter.receive(strict=True)["result"] == {}
        # Equality alone aliases both 1014.0 with 1014 above and true with 1 here.
        FakeHud.modes[1] = "raw-bool-id"
        previous = len(FakeHud.requests)
        adapter.send("ping", 1)
        refused = adapter.receive(strict=True)
        assert refused["id"] == 1 and refused["error"]["code"] == -32603
        assert len(FakeHud.requests) == previous + 1 and FakeHud.requests[-1]["authorized"]
        FakeHud.modes.pop(1)
        FakeHud.modes[1020] = "raw-finite"
        adapter.send("ping", 1020)
        assert adapter.receive(strict=True) == {"jsonrpc": "2.0", "id": 1020, "result": {"value": Decimal("0.125")}}
        adapter.send("ping", "final-valid-ping")
        assert adapter.receive(strict=True)["result"] == {}
    assert FakeHud.last_psk not in adapter.stderr


PROJECT_ROOT = SCRIPTS.parents[3]
PROJECT_META = {
    "tze-hud/label": PROJECT_ROOT.name,
    "tze-hud/project": PROJECT_ROOT.parent.parent.name if PROJECT_ROOT.parent.name == ".worktrees" else PROJECT_ROOT.name,
}


@pytest.mark.parametrize("stop", [None, signal.SIGTERM, signal.SIGINT, signal.SIGHUP])
def test_adapter_is_one_labeled_session_released_on_a_clean_stop(hud, stop):
    """Initialize sends the folder label and keeps the session id for later
    calls. Every clean stop DELETEs the session even with a call in flight.
    The controlled shutdown test checks the one-second DELETE deadline."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.modes["in-flight"] = "hold"
    with AdapterProcess(home) as adapter:
        adapter.ready()
        init = next(r for r in FakeHud.requests if r["body"]["method"] == "initialize")
        assert init["body"]["params"]["_meta"] == PROJECT_META
        assert init["body"]["params"]["clientInfo"] == {"name": "fixture", "version": "1"}
        assert init["session"] is None
        assert FakeHud.requests[-1]["session"] == "session-1"  # the readiness ping
        adapter.send("tools/call", "in-flight", {"name": "hud_input", "arguments": {"wait_ms": 30000}})
        wait_request("in-flight")
        assert adapter.stop(stop) == 0
        assert FakeHud.deletes == ["session-1"] and not FakeHud.release.is_set()
        assert "session-1" not in FakeHud.sessions


def next_tool_text(adapter):
    response = adapter.receive()
    return json.loads(response["result"]["content"][0]["text"])


def test_restart_notice_is_on_first_success_in_completion_order(hud):
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    with AdapterProcess(home) as adapter:
        adapter.ready()
        publish = {"name": "hud_publish", "arguments": {}}
        adapter.send("tools/call", "fresh", publish)
        assert next_tool_text(adapter) == {"ok": True}
        FakeHud.sessions.clear()
        adapter.send("tools/call", "failure", {"name": "hud_surfaces", "arguments": {}})
        failed = adapter.receive()["result"]
        assert failed["isError"] and "restarted" not in failed["content"][0]["text"]
        adapter.send("tools/list", "list")
        assert "tools" in adapter.receive()["result"]
        for i in range(4):
            adapter.send("tools/call", i, publish)
        assert [next_tool_text(adapter) for _ in range(4)] == [
            {"ok": True, "restarted": True}, {"ok": True}, {"ok": True}, {"ok": True}]
        # A second loss can be detected by the tool call itself.
        FakeHud.sessions.clear()
        adapter.send("tools/call", "again", publish)
        assert next_tool_text(adapter) == {"ok": True, "restarted": True}


def test_late_success_never_consumes_the_new_scope_notice(monkeypatch):
    _, client, _, _ = reinit_adapter(monkeypatch)
    client.session = "session-1"
    client.admit({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "hud_surfaces"}})
    stale = client.tasks[-1]
    client.session = "session-2"
    client.restart_pending = True

    def complete(task, text):
        response = {"jsonrpc": "2.0", "id": task.request["id"],
                    "result": {"content": [{"type": "text", "text": text}]}}
        task.output = json.dumps({"response": response}).encode()
        client.output.clear()
        client.result(task)
        return json.loads(client.output)["result"]["content"][0]["text"]

    assert complete(stale, "{}") == "{}"
    client.admit(dict(stale.request, id=2))
    original = r' {"s":"\u0061\u0062}"} '
    assert complete(client.tasks[-1], original) == original[:-2] + ',"restarted":true} '
    assert not client.restart_pending
    client.restart_pending = True
    client.admit(dict(stale.request, id=3))
    assert json.loads(complete(client.tasks[-1], " { } ")) == {"restarted": True}


def test_initial_upgrade_to_scopes_is_not_a_restart(hud):
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.no_session = True
    FakeHud.reply_mode = True
    with AdapterProcess(home) as adapter:
        adapter.ready()
        FakeHud.no_session = False
        adapter.send("tools/call", 100, {"name": "hud_publish", "arguments": {}})
        assert next_tool_text(adapter) == {"ok": True}


def test_adapter_reinitializes_once_after_404_and_retries_each_call(hud):
    """Four calls refused as an unknown session share one internal
    initialize (never forwarded) and are each retried once on the new id."""
    host, home = hud
    pair_for_adapter(host, home)
    with AdapterProcess(home) as adapter:
        adapter.ready()
        FakeHud.sessions.clear()  # the HUD restarted
        for n in range(4):
            adapter.send("ping", f"lost-{n}")
        answers = sorted((adapter.receive() for _ in range(4)), key=lambda r: r["id"])
        assert answers == [{"jsonrpc": "2.0", "id": f"lost-{n}", "result": {}} for n in range(4)]
        inits = [r for r in FakeHud.requests if r["body"]["method"] == "initialize"]
        assert len(inits) == 2, "one re-initialize for four refusals"
        assert inits[1]["body"]["params"]["clientInfo"] == {"name": "fixture", "version": "1"}
        assert inits[1]["body"]["params"]["_meta"] == PROJECT_META
        for n in range(4):
            sent = [r["session"] for r in FakeHud.requests if r["body"].get("id") == f"lost-{n}"]
            assert sent[-1] == "session-2" and len(sent) <= 2, sent
        adapter.send("ping", "after")
        assert adapter.receive() == {"jsonrpc": "2.0", "id": "after", "result": {}}
        assert not adapter.buffer, "no second initialize result reached the client"
        record = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.json"
        assert json.loads(record.read_text())["session"] == "session-2", "helpers follow the new id"

        # A retried call refused again fails instead of looping.
        FakeHud.modes["again"] = "unknown-session"
        adapter.send("ping", "again")
        response = adapter.receive()
        assert response["id"] == "again" and response["error"]["message"].startswith("HUD session ended")
        assert sum(r["body"].get("id") == "again" for r in FakeHud.requests) == 2
        assert [r["body"]["method"] for r in FakeHud.requests].count("initialize") == 3


def test_a_stopping_adapter_never_reinitializes(hud):
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.modes["held"] = "hold"
    with AdapterProcess(home) as adapter:
        adapter.ready()
        adapter.send("tools/call", "held", {"name": "hud_input", "arguments": {"wait_ms": 30000}})
        wait_request("held")
        FakeHud.sessions.clear()
        FakeHud.release.set()  # the held call now answers 404 while stopping
        adapter.stop()
    assert [r["body"]["method"] for r in FakeHud.requests].count("initialize") == 1


def test_session_label_is_the_project_folder_else_the_cwd(tmp_path, monkeypatch):
    import runpy
    module = runpy.run_path(str(SCRIPTS / "hud_mcp_stdio.py"), run_name="label_fixture")
    monkeypatch.setenv("CLAUDE_PROJECT_DIR", "/work/tze-hud/")
    assert module["session_label"]() == "tze-hud"
    monkeypatch.delenv("CLAUDE_PROJECT_DIR")
    monkeypatch.chdir(tmp_path)
    assert module["session_label"]() == tmp_path.name
    sent = module["with_label"]({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                                 "params": {"_meta": {"other": 1}}})
    assert sent["params"]["_meta"] == {
        "other": 1, "tze-hud/label": tmp_path.name, "tze-hud/project": tmp_path.name,
    }
    monkeypatch.setenv("CLAUDE_PROJECT_DIR", "/work/tze-hud/.worktrees/portal")
    assert module["with_label"]({})["params"]["_meta"] == {
        "tze-hud/label": "portal", "tze-hud/project": "tze-hud",
    }
    custom = {"params": {"_meta": {"tze-hud/project": "syzygy"}}}
    assert module["with_label"](custom)["params"]["_meta"]["tze-hud/project"] == "syzygy"


PORTAL_CLIENT = SCRIPTS.parents[1] / "hud-projection" / "scripts" / "portal_client.py"


def test_a_background_waiter_joins_the_adapter_session(hud):
    """The adapter keeps its session id in a private record for processes
    its client starts; portal_client.py's waiter sends it and so sees the
    replies to a portal the model attached through MCP. A clean stop removes
    the record."""
    host, home = hud
    pair_for_adapter(host, home)
    record = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.json"
    item = {"id": "in-1", "s": "portal:main", "text": "ship it"}
    env = {**os.environ, "HOME": str(home)}
    env.pop("HUD_HOST", None)
    with AdapterProcess(home) as adapter:
        adapter.ready()
        assert record.stat().st_mode & 0o777 == 0o600
        assert record.parent.stat().st_mode & 0o077 == 0
        saved = json.loads(record.read_text())
        assert saved["session"] == "session-1" and saved["adapter"] == adapter.process.pid
        assert FakeHud.last_psk not in record.read_text()
        FakeHud.inputs["session-1"] = [item]
        waiter = subprocess.run([sys.executable, str(PORTAL_CLIENT), "poll", "--wait-ms", "0", "--ack"],
                                capture_output=True, text=True, env=env, timeout=10)
        assert waiter.returncode == 0, waiter.stderr
        assert json.loads(waiter.stdout.splitlines()[0]) == item
        polls = [r for r in FakeHud.requests if r["body"].get("params", {}).get("name") == "hud_input"]
        assert polls and {r["session"] for r in polls} == {"session-1"}
        adapter.stop(None)
    assert not record.exists()


def crash_adapter(home):
    with AdapterProcess(home) as adapter:
        adapter.ready()
        assert adapter.stop(signal.SIGKILL) == -signal.SIGKILL
    return home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.json"


def test_death_watcher_only_fires_after_exit_and_pins_each_incarnation(hud):
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.modes[1] = "grace"
    method = "notifications/tze-hud/adapter-dead"
    ready_method = "notifications/tze-hud/adapter-ready"

    @contextmanager
    def watched():
        clock, worker = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        # Close the clock first so even a failed assertion releases the watcher.
        with worker, AdapterProcess(home, watch=worker, observe=True) as adapter, clock:
            worker.close()
            clock.settimeout(5)
            adapter.ready()
            assert clock.recv(128) == b"watching"
            yield adapter, clock

    def notices():
        return [r for r in FakeHud.requests if r["body"]["method"] == method]

    def readies():
        return [r for r in FakeHud.requests if r["body"]["method"] == ready_method]

    for generation in range(2):
        with watched() as (adapter, clock):
            init = [r for r in FakeHud.requests if r["body"]["method"] == "initialize"][-1]
            epoch = init["body"]["params"]["_meta"].get("tze-hud/adapter", 0)
            assert bool(epoch) == bool(generation)
            assert init["body"]["params"]["_meta"].get("tze-hud/adapter-confirm") is (True if generation else None)
            if generation:
                confirmed = wait_call(lambda r: r["body"]["method"] == ready_method)
                assert confirmed["authorized"] and confirmed["session"] == "session-1"
                assert confirmed["body"] == {"jsonrpc": "2.0", "method": ready_method, "params": {"adapter": epoch}}
            adapter.wait_for(requests=[], idle=True)
            adapter.send(method, params={"adapter": 0})  # A client cannot impersonate the watcher.
            adapter.send(ready_method, params={"adapter": 99})  # Nor confirm takeover from stdin.
            adapter.send("ping", "drain")
            assert adapter.receive() == {"jsonrpc": "2.0", "id": "drain", "result": {}}
            adapter.wait_for(requests=["drain"])
            adapter.wait_for(requests=[], idle=True)
            assert len(notices()) == generation
            assert len(readies()) == generation

            # Pin the live watcher for cleanup, then independently observe the
            # adapter's death and the watcher's entry into the full grace period.
            adapter.sample()
            signal.pidfd_send_signal(adapter.pidfd, signal.SIGKILL)
            assert adapter.process.wait(timeout=3) == -signal.SIGKILL
            request = clock.recv(128)
            assert request, "watcher exited without waiting for recovery"
            assert json.loads(request) == {"exited": True, "grace": 30}
            assert len(notices()) == generation
            clock.sendall(b"advance")
            assert adapter.stop() == -signal.SIGKILL
            assert not FakeHud.deletes
            assert len(notices()) == generation + 1
            sent = notices()[-1]
            assert sent["authorized"] and sent["session"] == "session-1"
            assert sent["body"] == {"jsonrpc": "2.0", "method": method, "params": {"adapter": epoch}}
    with watched() as (adapter, clock):
        assert adapter.stop() == 0
        assert clock.recv(128) == b""  # Clean shutdown cancels the armed watcher.
    assert len(notices()) == 2
    assert FakeHud.deletes == ["session-1"]


def test_confirmed_takeover_lost_reply_recovery_and_watcher_failure(hud):
    """A lost initialize reply or failed watcher startup leaves the prior watcher armed;
    subsequent recovery confirms takeover and fences the old watcher."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.modes[1] = "grace"
    FakeHud.enforce_grace = True
    dead_method = "notifications/tze-hud/adapter-dead"
    ready_method = "notifications/tze-hud/adapter-ready"

    @contextmanager
    def watched():
        clock, worker = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with worker, AdapterProcess(home, watch=worker, observe=True) as adapter, clock:
            worker.close()
            clock.settimeout(5)
            adapter.ready()
            assert clock.recv(128) == b"watching"
            yield adapter, clock

    def kill_into_grace(adapter, clock):
        adapter.sample()
        signal.pidfd_send_signal(adapter.pidfd, signal.SIGKILL)
        assert adapter.process.wait(timeout=3) == -signal.SIGKILL
        assert json.loads(clock.recv(128)) == {"exited": True, "grace": 30}

    def readies(session):
        return [r for r in FakeHud.requests if r["body"]["method"] == ready_method and r["session"] == session]

    # 1. Deliberately lost initialize reply: HUD stages pending nonce, replacement never arms watcher,
    #    old watcher still releases the session cleanly.
    with watched() as (first, clock1):
        kill_into_grace(first, clock1)
        FakeHud.drop_resume_reply = True
        with AdapterProcess(home) as lost:
            lost.send("initialize", 1, {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}})
            assert "error" in lost.receive()
        FakeHud.drop_resume_reply = False
        assert FakeHud.pending_nonces["session-1"] > 0
        assert FakeHud.adapter_nonces["session-1"] == 0
        assert not readies("session-1")
        clock1.sendall(b"advance")
        assert first.stop() == -signal.SIGKILL
    with FakeHud.condition:
        assert FakeHud.condition.wait_for(lambda: "session-1" not in FakeHud.sessions, 3)

    # 2. Lost initialize reply followed by Adapter #3 recovery before grace expires:
    #    Adapter #3 confirms takeover after arming its watcher, fencing Watcher #1;
    #    Watcher #3 then owns release when Adapter #3 dies.
    with watched() as (first, clock1):
        kill_into_grace(first, clock1)
        FakeHud.drop_resume_reply = True
        with AdapterProcess(home) as lost:
            lost.send("initialize", 1, {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}})
            assert "error" in lost.receive()
        FakeHud.drop_resume_reply = False
        lost_nonce = FakeHud.pending_nonces["session-2"]
        assert lost_nonce > 0 and FakeHud.adapter_nonces["session-2"] == 0
        # Drop/fail the first two adapter-ready attempts so bounded retry promotes the nonce.
        FakeHud.fail_ready_attempts = 2
        with watched() as (recovered, clock3):
            with FakeHud.condition:
                assert FakeHud.condition.wait_for(lambda: FakeHud.adapter_nonces.get("session-2", 0) > 0, 5)
            attempts = readies("session-2")
            assert len(attempts) == 3
            epoch3 = attempts[-1]["body"]["params"]["adapter"]
            assert epoch3 > 0 and epoch3 != lost_nonce
            assert FakeHud.adapter_nonces["session-2"] == epoch3
            assert FakeHud.pending_nonces["session-2"] == 0
            # Old watcher fires now and must be fenced.
            clock1.sendall(b"advance")
            assert first.stop() == -signal.SIGKILL
            wait_call(lambda r: r["body"]["method"] == dead_method and r["session"] == "session-2"
                      and r["body"]["params"]["adapter"] == 0)
            assert "session-2" in FakeHud.sessions
            recovered.send("ping", "still-live")
            assert recovered.receive() == {"jsonrpc": "2.0", "id": "still-live", "result": {}}
            # Killing Adapter #3 lets Watcher #3 cleanly release session-2.
            kill_into_grace(recovered, clock3)
            clock3.sendall(b"advance")
            assert recovered.stop() == -signal.SIGKILL
    with FakeHud.condition:
        assert FakeHud.condition.wait_for(lambda: "session-2" not in FakeHud.sessions, 3)

    # 3. Watcher spawn failure (both Popen OSError and early watcher exit before poll registration):
    #    replacement does NOT send adapter-ready, leaving the old watcher able to release.
    for index, fail_mode in enumerate(("oserror", "exit"), start=3):
        session_id = f"session-{index}"
        with watched() as (first, clock1):
            kill_into_grace(first, clock1)
            with AdapterProcess(home, watch_fail=fail_mode, observe=True) as replacement:
                replacement.ready()
                replacement.wait_for(requests=[], idle=True, watcher=False)
                assert not readies(session_id)
                assert FakeHud.adapter_nonces[session_id] == 0
                assert FakeHud.pending_nonces[session_id] > 0
                clock1.sendall(b"advance")
                assert first.stop() == -signal.SIGKILL
                with FakeHud.condition:
                    assert FakeHud.condition.wait_for(lambda: session_id not in FakeHud.sessions, 3)
            assert "session cleanup unavailable" in replacement.stderr

    # 4. 404 UnknownSession on adapter-ready triggers immediate reinitialize without stalling.
    with watched() as (first, clock1):
        kill_into_grace(first, clock1)
        FakeHud.expire_on_ready = True
        with AdapterProcess(home, observe=True) as replacement:
            replacement.send("initialize", 1, {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"}})
            assert replacement.receive()["result"]["serverInfo"]["name"] == "fake-upstream"
            replacement.send("notifications/initialized")
            with FakeHud.condition:
                assert FakeHud.condition.wait_for(lambda: "session-6" in FakeHud.sessions, 5)
            replacement.wait_for(requests=[], idle=True)
            replacement.send("ping", "after-404")
            assert replacement.receive() == {"jsonrpc": "2.0", "id": "after-404", "result": {}}
            assert FakeHud.requests[-1]["session"] == "session-6"
        clock1.sendall(b"advance")
        assert first.stop() == -signal.SIGKILL


def test_recover_same_client_then_release_on_clean_exit(hud):
    host, home = hud
    pair_for_adapter(host, home)
    record = crash_adapter(home)
    saved = json.loads(record.read_text())
    saved["unacked"] = ["handled"]
    record.write_text(json.dumps(saved))
    FakeHud.reply_mode = True
    FakeHud.inputs["session-1"] = [{"id": "handled"}, {"id": "new"}]
    with AdapterProcess(home) as resumed:
        initialized = resumed.ready()
        assert FakeHud.opened == 1 and FakeHud.requests[-1]["session"] == "session-1"
        assert "session-1" not in json.dumps(initialized)
        assert json.loads(record.read_text())["unacked"] == ["handled"]
        resumed.send("tools/call", 7, {"name": "hud_input", "arguments": {"wait_ms": 0}})
        assert next_tool_text(resumed)["items"] == [{"id": "new"}]
        with AdapterProcess(home) as concurrent:
            concurrent.ready()
            assert FakeHud.requests[-1]["session"] == "session-2"
            assert json.loads(record.read_text())["adapter"] == resumed.process.pid
        assert record.exists()
    assert not record.exists() and not FakeHud.sessions
    with AdapterProcess(home) as clean:
        clean.ready()
        assert FakeHud.requests[-1]["session"] == "session-3"


@pytest.mark.parametrize("case", ["legacy", "removed", "rotated", "moved", "tampered", "old-schema", "unsafe"])
def test_recovery_requires_private_matching_proof_and_server_acceptance(hud, case):
    host, home = hud
    pair_for_adapter(host, home)
    record = crash_adapter(home)
    saved = json.loads(record.read_text())
    if case == "rotated":
        assert pair(host, home).returncode == 0
    elif case == "removed":
        FakeHud.sessions.clear()
    elif case == "legacy":
        FakeHud.modes[1] = "legacy"
    elif case == "unsafe":
        record.chmod(0o644)
    elif case == "moved":
        saved["url"] = "http://127.0.0.1:1/mcp"
    elif case == "tampered":
        saved["session"] = "session-other"
    else:
        del saved["proof"]
    record.write_text(json.dumps(dict(saved, unacked=["other"])))
    with AdapterProcess(home) as replacement:
        replacement.ready()
        assert FakeHud.requests[-1]["session"] == "session-2"
        assert "unacked" not in json.loads(record.read_text())
        sent = FakeHud.requests[-2]["body"]["params"]["_meta"]
        assert ("tze-hud/resume" in sent) == (case in ("removed", "legacy"))


def test_recovery_rejects_echoed_private_id(hud):
    host, home = hud
    pair_for_adapter(host, home)
    crash_adapter(home)
    FakeHud.modes[1] = "echo"
    with AdapterProcess(home) as adapter:
        adapter.send("initialize", 1, {"clientInfo": {"name": "fixture", "version": "1"}})
        result = adapter.receive()
        assert "error" in result and "session-1" not in json.dumps(result)


def test_recovery_links_hooks_only_from_the_winning_adapter(hud):
    host, home = hud
    pair_for_adapter(host, home)
    crash_adapter(home)
    with tempfile.TemporaryDirectory(prefix="recover-") as runtime, AdapterProcess(home, runtime=runtime) as primary:
        primary.ready()
        path = Path(runtime) / "tze-hud" / f"claude-{os.getpid()}.sock"
        inode = path.stat().st_ino
        epoch = FakeHud.requests[-2]["body"]["params"]["_meta"]["tze-hud/adapter"]
        with AdapterProcess(home, runtime=runtime) as other:
            other.ready()
            assert path.stat().st_ino == inode
        assert path.stat().st_ino == inode
        with card_peer(primary) as peer:
            assert receive_card(peer)["ok"] is True
            link = next(r["body"]["params"]["_meta"] for r in FakeHud.requests
                        if "tze.hud/parent" in r["body"].get("params", {}).get("_meta", {}))
            assert link == {"tze.hud/parent": "session-1", "tze-hud/adapter": epoch}


def test_recovery_metadata_cannot_be_supplied_by_model(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with AdapterProcess(home) as adapter:
        adapter.send("initialize", 1, {"_meta": {
            "tze-hud/resume": "other", "tze.hud/parent": "other",
            "tze-hud/adapter": 123, "tze-hud/adapter-confirm": True,
        }})
        assert "result" in adapter.receive()
        assert FakeHud.requests[-1]["body"]["params"]["_meta"] == PROJECT_META


def test_a_crashed_adapters_record_is_not_joined(hud):
    """A record whose adapter is gone (or whose pid was reused) is ignored:
    the client stays the agent's unscoped caller."""
    host, home = hud
    pair_for_adapter(host, home)
    gone = subprocess.run([sys.executable, "-c", "import os; print(os.getpid())"],
                          capture_output=True, text=True, check=True)
    record = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.json"
    record.parent.mkdir(mode=0o700, parents=True)
    record.write_text(json.dumps({"schema": 1, "host": "127.0.0.1", "url": f"http://{host}/mcp",
                                  "session": "session-9", "adapter": int(gone.stdout)}))
    record.chmod(0o600)
    env = {**os.environ, "HOME": str(home), "HUD_HOST": host}
    subprocess.run([sys.executable, str(PORTAL_CLIENT), "poll", "--wait-ms", "0"],
                   capture_output=True, text=True, env=env, timeout=10)
    polls = [r for r in FakeHud.requests if r["body"].get("params", {}).get("name") == "hud_input"]
    assert polls and all(r["session"] is None for r in polls)


def test_a_failed_reinitialize_never_leaves_the_adapter_unscoped(hud):
    """After a 404 whose re-initialize fails (the HUD is still restarting),
    a later call never reaches the HUD without a session id: it waits on a
    fresh re-initialize and goes out on the new session."""
    host, home = hud
    pair_for_adapter(host, home)
    with AdapterProcess(home) as adapter:
        adapter.ready()
        FakeHud.sessions.clear()  # the HUD restarted
        FakeHud.modes["tze-hud-reinitialize"] = "hold"  # ...and is slow to answer
        adapter.send("ping", "lost")
        response = adapter.receive(timeout=6)
        assert response["id"] == "lost" and response["error"]["message"] == "HUD connection failed"
        del FakeHud.modes["tze-hud-reinitialize"]
        FakeHud.release.set()
        adapter.send("ping", "later")
        assert adapter.receive(timeout=6) == {"jsonrpc": "2.0", "id": "later", "result": {}}
        FakeHud.reply_mode = True
        adapter.send("tools/call", "after-ping", {"name": "hud_publish", "arguments": {}})
        assert next_tool_text(adapter) == {"ok": True, "restarted": True}
        later = [r["session"] for r in FakeHud.requests if r["body"].get("id") == "later"]
        assert later and None not in later, later
        assert all(r["session"] is not None for r in FakeHud.requests
                   if r["body"].get("method") not in ("initialize",)), "no call went out unscoped"


def reinit_adapter(monkeypatch):
    """An in-process adapter with a lost session, fake workers and a fake
    clock: (module, client, exits, clock). Set exits[pid] to exit a worker."""
    import runpy
    from types import SimpleNamespace
    from unittest.mock import MagicMock, Mock

    module = runpy.run_path(str(SCRIPTS / "hud_mcp_stdio.py"), run_name="reinit_fixture")
    client = module["Adapter"].__new__(module["Adapter"])
    client.__dict__.update(endpoint={}, selector=Mock(), tasks=[], output=bytearray(), retry=[],
                           output_registered=False, initialized=True, protocol="2025-06-18",
                           initializing=False, stop=False, fatal=False, owner=None,
                           had_session=True, session=None, presence=module["SessionPresence"](False),
                           init_request={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
    client.cards = module["CardLane"](client)
    exits = {}  # pid -> exit code once the worker has exited
    workers = []

    def popen(command, **kw):
        pid = 100 + len(workers)
        workers.append(SimpleNamespace(pid=pid, args=command, stdin=MagicMock(), stdout=Mock(),
                                       wait=Mock(), returncode=None,
                                       poll=lambda: exits.get(pid)))
        return workers[-1]

    clock = [100.0]
    monkeypatch.setattr(module["time"], "monotonic", lambda: clock[0])
    monkeypatch.setattr(module["subprocess"], "Popen", popen)
    monkeypatch.setattr(module["os"], "pidfd_open", lambda pid: pid)
    monkeypatch.setattr(module["os"], "close", lambda fd: None)
    monkeypatch.setattr(module["os"], "set_blocking", lambda *a: None)
    monkeypatch.setattr(module["signal"], "pidfd_send_signal", Mock())
    return module, client, exits, clock


@pytest.mark.parametrize("refusal", ["link", "publish"])
def test_card_admission_shares_one_second_and_refuses_immediately(hook_listener, monkeypatch, refusal):
    # Drive real IPC admission with a late worker result, before any timeout
    # can fire. Linking a sibling must not restart the admission clock.
    with monkeypatch.context() as patch:
        module, client, _, clock = reinit_adapter(patch)
        patch.setattr(module["time"], "sleep", lambda _: pytest.fail("delayed admission"))
        client.session = "primary"
        client.hooks, client.peers, client.env = hook_listener, {}, os.environ
        with card_peer(client, kind="permission") as peer:
            client.accept_hook()
            conn, = client.peers
            assert client.peers[conn] == 101
            clock[0] = 100.25
            client.hook_ready(conn)
            client.cards.start(clock[0])
            link, = client.tasks
            assert link.card.name == "link" and float(link.process.args[-1]) == 101
            if refusal == "publish":
                clock[0] = 100.75
                client.cards.result(client.tasks.pop().card, {"result": {}}, "sibling", False, now=clock[0])
                client.cards.start(clock[0])
                publish, = client.tasks
                assert publish.card.name == "publish" and float(publish.process.args[-1]) == 101
            clock[0] = 100.999
            client.cards.result(client.tasks.pop().card, {"error": {}}, None, False, now=clock[0])
            peer.setblocking(False)
            assert receive_card(peer) == {"end": "error"} and peer.recv(1) == b""
            assert not client.cards.pending and not client.cards.cards.live


def test_adapter_shutdown_uses_one_delete_and_shared_term_kill_deadlines(monkeypatch, capsys):
    # The real loop gets four workers which never exit, even after KILL.
    # Charge each signal 125 ms so per-worker deadline resets are visible.
    from unittest.mock import Mock

    module, client, _, clock = reinit_adapter(monkeypatch)
    client.session = "primary"
    for index in range(4):
        client.admit({"jsonrpc": "2.0", "id": index, "method": "ping"})
    workers = [task.pidfd for task in client.tasks]
    assert len(workers) == 4
    client.__dict__.update(stop=True, hooks=None, peers={}, input=bytearray(),
                           old_handlers={}, old_wakeup=-1, wake_read=-2, wake_write=-3, claim=Mock())
    sent, waits = [], []

    def send(fd, sig):
        sent.append((fd, sig))
        clock[0] += 0.125

    def advance(timeout):
        assert len(waits) < 2, "shutdown extended an expired cleanup deadline"
        waits.append((timeout, [t.abort_deadline for t in client.tasks]))
        clock[0] += timeout
        return []

    module["signal"].pidfd_send_signal.side_effect = send
    monkeypatch.setattr(module["signal"], "set_wakeup_fd", Mock())
    monkeypatch.setattr(module["time"], "sleep", lambda _: pytest.fail("cleanup started polling"))
    client.selector.select.side_effect = advance
    assert client.drive() == 1 and "unreaped worker" in capsys.readouterr().err
    assert sent == [(fd, sig) for sig in (signal.SIGTERM, signal.SIGKILL) for fd in workers]
    assert waits == [(0.5, [101] * 4), (0.5, [102] * 4)]
    assert float(client.ending.args[-1]) == client.ending_deadline == 101
    client.ending.stdin.write.assert_called_once()
    release = json.loads(client.ending.stdin.write.call_args.args[0])
    assert release["end"] is True and release["session"] == "primary"
    client.ending.wait.assert_called_once_with(timeout=0.05)  # Only the reap allowance remains.


def test_a_new_reinitialize_starts_while_the_abandoned_one_is_still_exiting(monkeypatch):
    """A timed-out re-initialize is abandoned but its worker may not have
    exited yet. The next call must start a fresh re-initialize anyway: the
    internal id never collides, never reaches the client, and the old
    worker's late exit does not fail the call waiting on the new one."""
    module, client, exits, clock = reinit_adapter(monkeypatch)
    reinit = module["REINIT_ID"]

    client.admit({"jsonrpc": "2.0", "id": "lost", "method": "ping"})
    abandoned = client.tasks[0]
    assert abandoned.internal and abandoned.request["id"] == reinit
    clock[0] = 103.0  # Past the re-initialize deadline; the worker has not exited.
    assert client.reap() and abandoned.cancelled and abandoned in client.tasks
    assert json.loads(client.output)["id"] == "lost"
    client.output.clear()

    client.admit({"jsonrpc": "2.0", "id": "later", "method": "ping"})
    fresh = client.tasks[-1]
    assert fresh is not abandoned and fresh.internal and not fresh.cancelled
    assert client.reinitializing and not client.output, bytes(client.output)

    exits[abandoned.process.pid] = -signal.SIGTERM  # The abandoned worker exits late.
    assert client.reap() and abandoned not in client.tasks
    assert client.reinitializing and [r["id"] for r, *_ in client.retry] == ["later"]
    assert not client.output, bytes(client.output)

    fresh.output = bytearray(json.dumps({"response": {"jsonrpc": "2.0", "id": reinit, "result": {}},
                                         "session": "session-2"}).encode())
    exits[fresh.process.pid] = 0
    assert client.reap() and not client.reinitializing and client.session == "session-2"
    later = client.tasks[-1]
    assert later.request["id"] == "later" and later.session == "session-2" and later.retried
    assert not client.output, bytes(client.output)


def test_a_reinitialize_aborted_before_its_deadline_fails_the_waiting_call(monkeypatch):
    """A broken job pipe or an oversized result aborts the re-initialize
    early. The call waiting on it fails at once instead of queueing behind
    a re-initialize that will never report."""
    _, client, exits, clock = reinit_adapter(monkeypatch)
    client.admit({"jsonrpc": "2.0", "id": "waiting", "method": "ping"})
    reinit = client.tasks[0]
    assert reinit.internal and client.reinitializing

    client.abort([reinit])  # What drive() does on BrokenPipeError or MAX_RESPONSE.
    assert not client.reinitializing and not client.retry
    assert json.loads(client.output)["id"] == "waiting"
    client.output.clear()

    exits[reinit.process.pid] = -signal.SIGTERM
    clock[0] = 100.5
    assert client.reap() and reinit not in client.tasks and not client.output


def test_a_reinitialize_refused_for_capacity_fails_the_waiting_call(monkeypatch):
    """With every worker slot taken, one by an abandoned re-initialize that is
    still exiting, the fresh re-initialize cannot start. The abandoned one
    does not count as running, so the waiting call fails now rather than
    waiting on it; the refused internal id never reaches the client."""
    from types import SimpleNamespace

    module, client, exits, clock = reinit_adapter(monkeypatch)
    client.admit({"jsonrpc": "2.0", "id": "lost", "method": "ping"})
    abandoned = client.tasks[0]
    clock[0] = 103.0
    assert client.reap() and abandoned.cancelled and abandoned in client.tasks
    client.output.clear()
    busy = [SimpleNamespace(request={"jsonrpc": "2.0", "id": f"busy-{n}", "method": "ping"},
                            internal=False, cancelled=False, presence=None, card=None)
            for n in range(module["MAX_WORKERS"] - 1)]
    client.tasks.extend(busy)

    client.admit({"jsonrpc": "2.0", "id": "waiting", "method": "ping"})
    assert client.tasks == [abandoned, *busy], "no fresh worker fits"
    assert not client.reinitializing and not client.retry
    replies = [json.loads(line) for line in bytes(client.output).splitlines()]
    assert [r["id"] for r in replies] == ["waiting"], replies


def test_a_loose_sessions_directory_is_made_private(hud):
    """A pre-existing group/world-readable sessions directory is tightened to
    0700 before the record is written, so helpers can read it."""
    host, home = hud
    pair_for_adapter(host, home)
    directory = home / ".config" / "tze-hud" / "sessions"
    directory.mkdir(mode=0o755)
    directory.chmod(0o755)
    with AdapterProcess(home) as adapter:
        adapter.ready()
        assert directory.stat().st_mode & 0o777 == 0o700
        assert (directory / f"{os.getpid()}.json").exists()


NO_SCOPES = "HUD build has no session scopes; ask the owner to update the HUD, then retry"


def test_unscoped_adapter_refuses_tool_calls_single_flight_and_stays_idle(hud):
    """R1.1 S1-S3: on a scope-less HUD, initialize and tools/list succeed unchanged,
    idle sends nothing, tools/call is refused with one single-flight internal
    initialize and never reaches the HUD, and a queued tools/list still runs."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.no_session = True
    FakeHud.inputs[None] = []
    record = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.json"
    with AdapterProcess(home, observe=True) as adapter:
        init = adapter.ready()
        assert init["result"]["instructions"] == "upstream sentinel"
        assert not record.exists()
        adapter.send("tools/list", "list-1")
        listed = adapter.receive()
        assert [t["name"] for t in listed["result"]["tools"]] == [
            "hud_surfaces", "hud_publish", "hud_hold", "hud_clear", "hud_input",
        ]
        # R1.1 S3: idle sends nothing.
        count_idle = len(FakeHud.requests)
        adapter.wait_for(requests=["list-1"])
        adapter.wait_for(idle=True, requests=[])
        assert len(FakeHud.requests) == count_idle

        # R1.1 S1: tools/call attempts one internal initialize and refuses without sending tools/call.
        adapter.send("tools/call", "c0", {"name": "hud_surfaces", "arguments": {}})
        refused = adapter.receive()
        assert refused == {"jsonrpc": "2.0", "id": "c0", "error": {"code": -32603, "message": NO_SCOPES}}
        assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)

        # R1.1 S2: four concurrent calls share one internal initialize; queued tools/list still runs.
        inits_before = sum(r["body"]["method"] == "initialize" for r in FakeHud.requests)
        FakeHud.modes["tze-hud-reinitialize"] = "hold"
        # Send all five frames in one write (< PIPE_BUF) so frames() queues all four
        # tools/call and tools/list into self.retry before the worker receives its job.
        batch = b"\n".join(
            json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}).encode()
            for req_id, method, params in [
                *[(f"c-{n}", "tools/call", {"name": "hud_surfaces", "arguments": {}}) for n in range(4)],
                ("list-queued", "tools/list", {}),
            ]
        )
        adapter.send("", raw=batch)
        wait_request("tze-hud-reinitialize")
        FakeHud.release.set()
        replies = {r["id"]: r for r in (adapter.receive() for _ in range(5))}
        for n in range(4):
            assert replies[f"c-{n}"] == {"jsonrpc": "2.0", "id": f"c-{n}",
                                         "error": {"code": -32603, "message": NO_SCOPES}}
        assert len(replies["list-queued"]["result"]["tools"]) == 5
        assert sum(r["body"]["method"] == "initialize" for r in FakeHud.requests) == inits_before + 1
        assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)
        assert not record.exists()


def test_unscoped_adapter_scopes_on_next_tool_call_and_helper_joins(hud):
    """R1.2 S1/S5, R1.3 S4/S5: an in-flight tools/list finishes while the next
    tools/call opens one labelled scope, writes the session record, and sends no
    extra initialize on later calls; helpers stay unscoped before and join after."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.no_session = True
    FakeHud.inputs[None] = []
    record = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.json"
    env = {**os.environ, "HOME": str(home), "HUD_HOST": host}
    with AdapterProcess(home) as adapter:
        adapter.ready()
        # R1.3 S4/S5: helper finds no record while unscoped and acts as an ordinary client.
        before = subprocess.run([sys.executable, str(PORTAL_CLIENT), "poll", "--wait-ms", "0"],
                                capture_output=True, text=True, env=env, timeout=10)
        assert before.returncode == 3, before.stderr
        unscoped_polls = [r for r in FakeHud.requests if r["body"].get("params", {}).get("name") == "hud_input"]
        assert unscoped_polls and all(r["session"] is None for r in unscoped_polls)

        # R1.2 S5: tools/list in flight when HUD updates and tools/call triggers scoping.
        FakeHud.modes["list-flight"] = "hold"
        adapter.send("tools/list", "list-flight")
        wait_request("list-flight")
        FakeHud.no_session = False
        inits_before = sum(r["body"]["method"] == "initialize" for r in FakeHud.requests)
        FakeHud.inputs["session-1"] = [{"id": "in-1", "s": "zone:notification-area", "text": "ok"}]
        adapter.send("tools/call", "scoped-1", {"name": "hud_input", "arguments": {"wait_ms": 0}})
        wait_request("scoped-1")
        FakeHud.release.set()
        replies = {r["id"]: r for r in (adapter.receive() for _ in range(2))}
        assert len(replies["list-flight"]["result"]["tools"]) == 5
        assert json.loads(replies["scoped-1"]["result"]["content"][0]["text"]) == {
            "items": [{"id": "in-1", "s": "zone:notification-area", "text": "ok"}],
        }
        assert not adapter.buffer, "internal initialize never forwarded to client"
        inits = [r for r in FakeHud.requests if r["body"]["method"] == "initialize"]
        assert len(inits) == inits_before + 1
        assert inits[-1]["body"]["params"]["_meta"] == PROJECT_META
        assert json.loads(record.read_text())["session"] == "session-1"

        # Scoped HUD sees no extra initialize on later calls.
        adapter.send("tools/call", "scoped-2", {"name": "hud_input", "arguments": {"wait_ms": 0}})
        assert adapter.receive()["id"] == "scoped-2"
        assert sum(r["body"]["method"] == "initialize" for r in FakeHud.requests) == inits_before + 1

        # R1.3 S5: new helper joins session-1; an ordinary unscoped client does not see session-1 input.
        after = subprocess.run([sys.executable, str(PORTAL_CLIENT), "poll", "--wait-ms", "0"],
                               capture_output=True, text=True, env={**os.environ, "HOME": str(home)}, timeout=10)
        assert after.returncode == 0 and json.loads(after.stdout.splitlines()[0])["id"] == "in-1"
        other_home = home / "other"
        other_home.mkdir()
        pair(host, other_home)
        ordinary = subprocess.run([sys.executable, str(PORTAL_CLIENT), "poll", "--wait-ms", "0"],
                                  capture_output=True, text=True,
                                  env={**os.environ, "HOME": str(other_home), "HUD_HOST": host}, timeout=10)
        assert ordinary.returncode == 3 and ordinary.stdout.strip() == ""


def test_unscoped_adapter_down_hud_and_rpc_error_outcomes(hud):
    """R1.2 S4 & G4: a down HUD returns 'HUD connection failed' with no reconnect
    advice; an unscoped JSON-RPC error from initialize is returned unchanged while
    a post-404 JSON-RPC error keeps 'HUD session ended...'."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.no_session = True
    with AdapterProcess(home) as adapter:
        adapter.ready()
        FakeHud.modes["tze-hud-reinitialize"] = "drop"
        adapter.send("tools/call", "down-1", {"name": "hud_surfaces", "arguments": {}})
        down = adapter.receive()
        assert down == {"jsonrpc": "2.0", "id": "down-1",
                        "error": {"code": -32603, "message": "HUD connection failed"}}
        assert "reconnect" not in down["error"]["message"].lower()

        FakeHud.modes["tze-hud-reinitialize"] = "rpc-error"
        adapter.send("tools/call", "rpc-1", {"name": "hud_surfaces", "arguments": {}})
        rpc = adapter.receive()
        assert rpc == {"jsonrpc": "2.0", "id": "rpc-1",
                       "error": {"code": -32001, "message": "sessions unavailable"}}
        assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)

        del FakeHud.modes["tze-hud-reinitialize"]
        FakeHud.no_session = False
        adapter.send("tools/call", "ok-1", {"name": "hud_surfaces", "arguments": {}})
        assert adapter.receive()["id"] == "ok-1"

        # Post-404 JSON-RPC error from initialize keeps "HUD session ended; reconnect ...".
        FakeHud.sessions.clear()
        FakeHud.modes["tze-hud-reinitialize"] = "rpc-error"
        adapter.send("ping", "post-404-rpc")
        ended = adapter.receive()
        assert ended["id"] == "post-404-rpc"
        assert ended["error"]["message"] == "HUD session ended; reconnect the tze-hud MCP server"


def test_unscoped_hook_card_rescopes_and_opens_sibling(hud):
    """R1.2 S2: a hook card while unscoped triggers re-initialize, ends error on a
    scope-less HUD, and once scoped opens the linked sibling and shows the card."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.no_session = True
    with tempfile.TemporaryDirectory(prefix="hud-card-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            inits_before = sum(r["body"]["method"] == "initialize" for r in FakeHud.requests)
            with card_peer(adapter) as peer:
                assert receive_card(peer) == {"end": "error"}
            assert sum(r["body"]["method"] == "initialize" for r in FakeHud.requests) == inits_before + 1
            assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)

            FakeHud.no_session = False
            with card_peer(adapter) as peer:
                assert receive_card(peer)["ok"] is True
                sibling, card = wait_card()
                primary = FakeHud.parents[sibling]
                assert primary == "session-1" and sibling != primary
                deliver_card_action(sibling, "question", "ans-1", card["content"]["actions"][0]["callback_id"])
                assert receive_card(peer) == {"end": "answer", "index": 0}


def test_unscoped_hook_events_rescope_after_30s_with_current_state_and_no_stale_mirror(hud, monkeypatch):
    """R1.2 S3: hook events while unscoped keep current presence in memory, discard
    stale mirror deliveries, do nothing before 30 s, and re-scope on the first
    event at or after 30 s."""
    # Exact 30.0 s boundary with fake clock.
    with monkeypatch.context() as patch:
        module, client, exits, clock = reinit_adapter(patch)
        client.had_session = False
        client.unscoped = True
        client.session = None
        client.last_rescope = 100.0
        client.presence = module["SessionPresence"](True)
        client.peers = {}
        client.close_peer = lambda peer: None

        def feed(event):
            patch.setattr(module["hud_hook_socket"], "receive_event", lambda peer, allow_card=True: event)
            client.peers["p"] = 999.0
            client.hook_ready("p")

        clock[0] = 110.0
        feed({"event": "UserPromptSubmit", "session": "cc", "prompt": "p1"})
        clock[0] = 129.9
        feed({"event": "Stop", "session": "cc", "prompt": "p1", "content": "stale final reply"})
        assert client.presence.state == ("done", None)
        assert client.presence.pending == {} and not client.tasks and not client.reinitializing

        clock[0] = 130.0
        feed({"event": "UserPromptSubmit", "session": "cc", "prompt": "p2"})
        assert client.reinitializing and len(client.tasks) == 1 and client.tasks[0].internal
        assert client.presence.pending == {}
        reinit = client.tasks[0]
        reinit.output = bytearray(json.dumps({"response": {"jsonrpc": "2.0", "id": module["REINIT_ID"], "result": {}},
                                              "session": "session-1"}).encode())
        exits[reinit.process.pid] = 0
        assert client.reap() and client.session == "session-1" and client.had_session and not client.unscoped
        assert list(client.presence.pending) == ["state"]
        assert client.presence.pending["state"].params == {"state": "working"}

    # Exercise both sides of that window with the real hook and adapter.
    # Enable the second phase only after the first Stop reached the selector.
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.no_session = True
    with tempfile.TemporaryDirectory(prefix="hud-hook-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, mirror=True, hook_rescope=True, observe=True) as adapter:
            adapter.ready()
            inits_before = sum(r["body"]["method"] == "initialize" for r in FakeHud.requests)
            hook_event(adapter, "UserPromptSubmit", prompt_id=PROMPT)
            hook_event(adapter, "Stop", prompt_id=PROMPT, last_assistant_message="stale reply")
            adapter.wait_for(active=True)
            adapter.wait_for(active=False, idle=True)
            adapter.send("ping", "sync-pre")
            assert adapter.receive() == {"jsonrpc": "2.0", "id": "sync-pre", "result": {}}
            assert sum(r["body"]["method"] == "initialize" for r in FakeHud.requests) == inits_before
            assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)
            FakeHud.no_session = False
            adapter.rescope_enabled.touch()
            hook_event(adapter, "UserPromptSubmit", prompt_id="11111111-2222-3333-4444-555555555555")
            sent = wait_state("working", "session-1")
            assert sent["session"] == "session-1"
            adapter.send("ping", "sync-post")
            assert adapter.receive() == {"jsonrpc": "2.0", "id": "sync-post", "result": {}}
            assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)


def test_two_unscoped_adapters_scope_independently_and_isolate_input(hud):
    """R1.3 S3: two adapters crossing an update scope independently with labels,
    and A's input never appears in B's hud_input before or after."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.no_session = True
    with AdapterProcess(home, host=host) as first, AdapterProcess(home, host=host) as second:
        first.ready()
        second.ready()
        first.send("tools/call", "a-before", {"name": "hud_publish", "arguments": {}})
        second.send("tools/call", "b-before", {"name": "hud_input", "arguments": {"wait_ms": 0}})
        assert first.receive()["error"]["message"] == NO_SCOPES
        assert second.receive()["error"]["message"] == NO_SCOPES
        assert not any(r["body"]["method"] == "tools/call" for r in FakeHud.requests)

        FakeHud.no_session = False
        FakeHud.inputs["session-1"] = [{"id": "a-1", "s": "zone:notification-area", "action": "yes"}]
        FakeHud.inputs["session-2"] = []
        first.send("tools/call", "a-after", {"name": "hud_input", "arguments": {"wait_ms": 0}})
        a_reply = first.receive()
        second.send("tools/call", "b-after", {"name": "hud_input", "arguments": {"wait_ms": 0}})
        b_reply = second.receive()
        assert json.loads(a_reply["result"]["content"][0]["text"]) == {
            "items": [{"id": "a-1", "s": "zone:notification-area", "action": "yes"}],
        }
        assert json.loads(b_reply["result"]["content"][0]["text"]) == {"items": []}
        sessions = {r["body"].get("id"): r["session"] for r in FakeHud.requests
                    if r["body"].get("id") in ("a-after", "b-after")}
        assert sessions == {"a-after": "session-1", "b-after": "session-2"}


def push_input(session, *items):
    with FakeHud.condition:
        FakeHud.inputs.setdefault(session, []).extend(items)
        FakeHud.condition.notify_all()


def run_reply_hook(adapter, payload=b'{"tool_calls":[]}', *, expire=False):
    if not expire:
        adapter.reservation_guard.touch()
    try:
        res = subprocess.run(
            [sys.executable, "-I", "-S", str(Path(__file__).with_name("adapter_fixture.py")), "--reply-hook"],
            input=payload, capture_output=True, timeout=5, env=adapter.env,
        )
    finally:
        adapter.reservation_guard.unlink(missing_ok=True)
    assert res.returncode == 0 and res.stderr == b""
    return json.loads(res.stdout) if res.stdout else None


def wait_acked(*ids):
    """A matching ACK request must reach the HUD and actually remove these items."""
    wanted = set(ids)
    with FakeHud.condition:
        assert FakeHud.condition.wait_for(
            lambda: any(r["body"].get("id") == "tze-hud-replies"
                        and wanted <= set(r["body"]["params"]["arguments"].get("ack", []))
                        for r in FakeHud.requests)
            and not any(i["id"] in wanted for i in FakeHud.inputs["session-1"]), 3,
        )


def reply_peer(runtime):
    peer = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    peer.settimeout(3)
    peer.connect(str(Path(runtime) / "tze-hud" / f"claude-{os.getpid()}.sock"))
    return peer


def reserve(peer):
    peer.sendall(b'{"v":1,"op":"replies"}')
    token, sep, body = peer.recv(12 * 1024).partition(b"\n")
    assert sep and body and len(token) == 16
    return token.decode()


def publish_portal(adapter, req_id="pub-1", surface="portal:main"):
    adapter.send("tools/call", req_id, {
        "name": "hud_publish", "arguments": {"surface": surface, "content": "hi"},
    })
    reply = adapter.receive()
    assert reply["id"] == req_id and not reply["result"].get("isError")


def test_roster_instruction_before_first_publish(hud, monkeypatch):
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    monkeypatch.setenv("TZE_HUD_ROSTER_REPLY", "1")
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            hook_event(adapter, "UserPromptSubmit")
            assert "reply_turn" not in wait_state("working")["body"]["params"]
            current = {"session_id": "fixture", "prompt_id": PROMPT}
            assert run_reply_hook(adapter, json.dumps(current).encode()) is None
            state = wait_call(lambda r: r["body"]["method"] == STATE_METHOD
                              and "reply_turn" in r["body"]["params"])
            poll = wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")
            assert poll["session"] == state["session"] == "session-1"
            assert poll["body"]["params"]["_meta"] == {
                "tze-hud/turn": state["body"]["params"]["reply_turn"], "tze-hud/dock-only": True}
            lease = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.waiter"
            lease.write_text(f"{os.getpid()}\n")
            lease.chmod(0o600)
            assert run_reply_hook(adapter) is None
            wait_call(lambda r: r["body"]["method"] == STATE_METHOD
                      and r["body"]["params"].get("reply_waiting") is True)
            # Only drop the lease once the adapter has reaped both the
            # cancelled poll and the worker publishing its paused state.
            adapter.wait_for(polling=True)
            adapter.wait_for(waiting=True, polling=False, idle=True)
            lease.unlink()
            assert run_reply_hook(adapter, json.dumps(current).encode()) is None  # resume polling
            adapter.wait_for(waiting=False, polling=True)
            push_input("session-1", {"id": "d1", "s": "dock:session", "text": "use staging"},
                       {"id": "x", "s": "portal:other", "text": "leave alone"})
            adapter.wait_for(cached=["d1"])
            for invalid in ({**current, "session_id": "other"}, {**current, "prompt_id": "old"},
                            {**current, "session_id": None}):
                payload = json.dumps(invalid, separators=(",", " : ")).encode()
                assert run_reply_hook(adapter, payload, expire=True) is None
                # A mismatched roster identity receives a reservation, then
                # declines it. The next query must see its actual expiry.
                adapter.wait_for(reserved=True)
                adapter.wait_for(reserved=False, cached=["d1"])
            for invalid in ({**current, "agent_id": "sub"}, {}):
                assert run_reply_hook(adapter, json.dumps(invalid).encode()) is None
            got = run_reply_hook(adapter, json.dumps(current).encode())
            assert got["hookSpecificOutput"]["additionalContext"].endswith("dock:session: use staging")
            wait_acked("d1")
            assert run_reply_hook(adapter) is None
            assert [i["id"] for i in FakeHud.inputs["session-1"]] == ["x"]
            publish_portal(adapter)
            wait_call(lambda r: r["body"].get("params", {}).get("_meta", {}).get("tze-hud/dock-only") is False)
            # The first unrestricted poll can already have returned the held
            # portal item before the next dock instruction is even enqueued.
            payload = json.dumps(current).encode()
            adapter.wait_for(cached=["x"])
            portal = run_reply_hook(adapter, payload)
            assert portal["hookSpecificOutput"]["additionalContext"].endswith("portal:other: leave alone")
            wait_acked("x")
            push_input("session-1", {"id": "d2", "s": "dock:session", "text": "second"})
            adapter.wait_for(cached=["d2"])
            dock = run_reply_hook(adapter, payload)
            assert dock["hookSpecificOutput"]["additionalContext"].endswith("dock:session: second")
            hook_event(adapter, "Stop")
            assert "reply_turn" not in wait_state("done")["body"]["params"]


def test_reply_lane_delivery_shapes_formatting_and_receipt_exclusion(hud):
    """R8.1 S1-S8: portal reply, typed card answer, press, dismiss-named press,
    human X dismiss, multi-line indent + ANSI strip, receipt exclusion, empty=0."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            publish_portal(adapter)
            hook_event(adapter, "UserPromptSubmit")
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")
            # R8.1 S7: nothing pending -> 0 bytes.
            assert run_reply_hook(adapter) is None

            # R8.1 S1-S6: all shapes in one batch, plus displaced receipt excluded.
            push_input(
                "session-1",
                {"id": "i1", "s": "portal:main", "text": "yes, ship it"},
                {"id": "i2", "s": "zone:notification-area", "key": "deploy", "action": "reply1", "text": "use staging"},
                {"id": "i3", "s": "zone:notification-area", "key": "deploy", "action": "approve"},
                {"id": "i4", "s": "zone:notification-area", "key": "deploy", "action": "dismiss"},
                {"id": "i5", "s": "zone:notification-area", "key": "deploy", "action": "dismiss", "kind": "dismiss"},
                {"id": "i6", "s": "zone:notification-area", "key": "old", "kind": "displaced"},
                {"id": "i7", "s": "portal:main", "text": "line1\x1b[31m\x07\nline2\tkeep"},
            )
            delivered = ["i1", "i2", "i3", "i4", "i5", "i7"]
            adapter.wait_for(cached=delivered)
            got = run_reply_hook(adapter)
            assert got == {
                "hookSpecificOutput": {
                    "hookEventName": "PostToolBatch",
                    "additionalContext": (
                        "Owner replied on the HUD (no ACK needed):\n"
                        "portal:main: yes, ship it\n"
                        "zone:notification-area key=deploy action=reply1: use staging\n"
                        "zone:notification-area key=deploy action=approve: (pressed)\n"
                        "zone:notification-area key=deploy action=dismiss: (pressed)\n"
                        "zone:notification-area key=deploy: (dismissed)\n"
                        "portal:main: line1\n  line2\tkeep"
                    ),
                }
            }
            # Next batch prints nothing; adapter ACKs i1-i5,i7 and leaves displaced i6 in hud_input.
            assert run_reply_hook(adapter) is None
            wait_acked(*delivered)
            adapter.send("tools/call", "in-after", {"name": "hud_input", "arguments": {"wait_ms": 0}})
            resp = json.loads(adapter.receive()["result"]["content"][0]["text"])
            assert [i["id"] for i in resp["items"]] == ["i6"]


def test_reply_lane_long_preview_and_multi_batch_caps(hud):
    """R8.2 S1-S2: >2048B reply previews 512B at UTF-8 boundary once across turns and
    stays in hud_input; >2048B / >8 items split in order across batches."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    # 511 ASCII bytes + 3-byte UTF-8 char '雪' + padding = 3912 UTF-8 bytes total.
    long_text = "a" * 511 + "雪" + "b" * (3912 - 511 - 3)
    assert len(long_text.encode("utf-8")) == 3912
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            publish_portal(adapter)
            hook_event(adapter, "UserPromptSubmit")
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")
            push_input("session-1", {"id": "big-1", "s": "portal:main", "text": long_text})
            adapter.wait_for(cached=["big-1"])
            got = run_reply_hook(adapter)
            ctx = got["hookSpecificOutput"]["additionalContext"]
            assert ctx == (
                "Owner replied on the HUD (no ACK needed):\n"
                f"portal:main (first 512 of 3912 bytes; not ACKed, read it with hud_input): {'a' * 511}"
            )
            # No repeat on next batch or after Stop + new turn.
            assert run_reply_hook(adapter) is None
            hook_event(adapter, "Stop", last_assistant_message=None)
            adapter.wait_for(active=False, idle=True)
            hook_event(adapter, "UserPromptSubmit", prompt_id="11111111-2222-3333-4444-555555555555")
            adapter.wait_for(active=True, polling=True)
            adapter.wait_for(cached=[], idle=True)
            assert run_reply_hook(adapter) is None
            adapter.wait_for(cached=[], polling=True)
            adapter.wait_for(cached=[], idle=True)
            # Model hud_input still receives it whole and can ACK it.
            adapter.send("tools/call", "read-big", {"name": "hud_input", "arguments": {"wait_ms": 0}})
            resp = json.loads(adapter.receive()["result"]["content"][0]["text"])
            assert resp["items"] == [{"id": "big-1", "s": "portal:main", "text": long_text}]
            adapter.send("tools/call", "ack-big", {"name": "hud_input", "arguments": {"ack": ["big-1"], "wait_ms": 0}})
            adapter.receive()

            # R8.2 S2: 10 short items split 8 + 2 in order, and 3x1000B split 2 + 1 in order.
            assert run_reply_hook(adapter) is None  # arm the next poll before queueing
            push_input("session-1", *[{"id": f"m{i}", "s": "portal:main", "text": f"msg-{i}"} for i in range(10)])
            adapter.wait_for(cached=[f"m{i}" for i in range(10)])
            b1 = run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"].splitlines()[1:]
            assert b1 == [f"portal:main: msg-{i}" for i in range(8)]
            adapter.wait_for(cached=["m8", "m9"], unacked=[])
            b2 = run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"].splitlines()[1:]
            assert b2 == ["portal:main: msg-8", "portal:main: msg-9"]
            assert run_reply_hook(adapter) is None

            wait_acked("m8", "m9")
            push_input("session-1", *[{"id": f"k{i}", "s": "portal:main", "text": chr(65 + i) * 1000} for i in range(3)])
            adapter.wait_for(cached=["k0", "k1", "k2"])
            c1 = run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"].splitlines()[1:]
            assert len(c1) == 2 and c1[0].endswith("A" * 1000) and c1[1].endswith("B" * 1000)
            adapter.wait_for(cached=["k2"])
            c2 = run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"].splitlines()[1:]
            assert len(c2) == 1 and c2[0].endswith("C" * 1000)


def test_reply_lane_exactly_once_model_input_ack_piggyback_and_reservation_expiry(hud):
    """R8.3 S2-S4: in-flight model hud_input blocks hook; model-seen items never hit
    hook; piggybacked ack suppresses duplicate; expired reservation is not acked."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            publish_portal(adapter)
            hook_event(adapter, "UserPromptSubmit")
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")

            # R8.3 S2: model hud_input in flight -> hook gets nothing; returned item never goes to hook.
            push_input("session-1", {"id": "seen-1", "s": "portal:main", "text": "model took"})
            adapter.wait_for(cached=["seen-1"])
            FakeHud.modes["m-in-1"] = "hold"
            adapter.send("tools/call", "m-in-1", {"name": "hud_input", "arguments": {"wait_ms": 0}})
            wait_request("m-in-1")
            assert run_reply_hook(adapter) is None
            FakeHud.release.set()
            m_resp = json.loads(adapter.receive()["result"]["content"][0]["text"])
            assert [i["id"] for i in m_resp["items"]] == ["seen-1"]
            FakeHud.release.clear()
            assert run_reply_hook(adapter) is None
            adapter.wait_for(polling=True)
            adapter.wait_for(cached=[], idle=True)
            adapter.send("tools/call", "m-ack", {"name": "hud_input", "arguments": {"ack": ["seen-1"], "wait_ms": 0}})
            adapter.receive()

            # R8.3 S3: hold lane ACK so model hud_input must piggyback the confirmed id.
            push_input("session-1", {"id": "pig-1", "s": "portal:main", "text": "hook took"})
            assert run_reply_hook(adapter) is None  # triggers lane poll to read pig-1
            adapter.wait_for(cached=["pig-1"])
            FakeHud.modes["tze-hud-replies"] = "hold"
            got = run_reply_hook(adapter)
            assert "hook took" in got["hookSpecificOutput"]["additionalContext"]
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies"
                      and r["body"]["params"]["arguments"].get("ack") == ["pig-1"])
            # Session record holds unacked while lane ACK is held.
            rec = json.loads((home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.json").read_text())
            assert "pig-1" in rec.get("unacked", [])
            # Model hud_input carries piggybacked ack=["pig-1"] and receives no duplicate.
            adapter.send("tools/call", "m-pig", {"name": "hud_input", "arguments": {"wait_ms": 0}})
            m_pig = json.loads(adapter.receive()["result"]["content"][0]["text"])
            assert m_pig["items"] == []
            sent = [r for r in FakeHud.requests if r["body"].get("id") == "m-pig"][-1]
            assert "pig-1" in sent["body"]["params"]["arguments"]["ack"]
            del FakeHud.modes["tze-hud-replies"]

            # R8.3 S4: reservation without took expires at 50 ms. Keeping the
            # peer open makes EOF a signal from the adapter's actual deadline.
            push_input("session-1", {"id": "exp-1", "s": "portal:main", "text": "retry me"})
            FakeHud.release.set()
            adapter.wait_for(cached=["exp-1"])
            with reply_peer(runtime) as peer:
                token = reserve(peer)
                assert peer.recv(1) == b""
            with reply_peer(runtime) as peer:
                peer.sendall(json.dumps({"v": 1, "op": "took", "t": token}).encode())
                assert peer.recv(1) == b""
            # Late took was ignored -> exp-1 was not acked and arrives on next batch.
            got2 = run_reply_hook(adapter)
            assert "retry me" in got2["hookSpecificOutput"]["additionalContext"]


def test_reply_lane_waiter_lease_coordination(hud):
    """R8.3 S5 & G6: a waiter sees an expired reservation; dead-pid lease
    replacement keeps the lane down while the new waiter runs."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    env = {**os.environ, "HOME": str(home)}
    env.pop("HUD_HOST", None)
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            publish_portal(adapter)
            hook_event(adapter, "UserPromptSubmit")
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")

            # Case 1: waiter started during an EXPIRED reservation does not ACK it; lane then delivers once.
            push_input("session-1", {"id": "w-exp", "s": "portal:main", "text": "stay for lane"})
            adapter.wait_for(cached=["w-exp"], idle=True)
            with reply_peer(runtime) as peer:
                reserve(peer)
                # No took. Establish expiry explicitly before the real waiter
                # joins. The boundary during handoff is driven separately.
                assert peer.recv(1) == b""
            waiter = subprocess.run(
                [sys.executable, str(PORTAL_CLIENT), "poll", "--wait-ms", "0"],
                capture_output=True, text=True, env=env, timeout=10,
            )
            assert waiter.returncode == 0 and json.loads(waiter.stdout.strip())["id"] == "w-exp"
            assert "w-exp" in [i["id"] for i in FakeHud.inputs["session-1"]]
            got = run_reply_hook(adapter)
            assert "stay for lane" in got["hookSpecificOutput"]["additionalContext"]

            # Case 2: dead-pid lease is replaced by new waiter, keeping lane down while waiter runs.
            wait_acked("w-exp")
            dead = subprocess.run([sys.executable, "-c", "import os; print(os.getpid())"],
                                  capture_output=True, text=True, check=True)
            lease = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.waiter"
            lease.write_text(dead.stdout)
            lease.chmod(0o600)
            # The waiter's poll only reaches the HUD after it acquired the
            # lease. Keep it there until the competing hook has run.
            FakeHud.modes[1] = "hold"
            proc = subprocess.Popen(
                [sys.executable, str(PORTAL_CLIENT), "poll", "--wait-ms", "5000", "--ack"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
            )
            try:
                wait_call(lambda r: r["body"].get("id") == 1
                          and r["body"].get("params", {}).get("arguments", {}).get("wait_ms") == 5000)
                assert lease.read_text().strip() == str(proc.pid)
                push_input("session-1", {"id": "w-live", "s": "portal:main", "text": "only waiter"})
                assert run_reply_hook(adapter) is None
                FakeHud.release.set()
                out, err = proc.communicate(timeout=5)
                assert proc.returncode == 0 and json.loads(out.strip())["id"] == "w-live", err
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
            assert not lease.exists()
            assert run_reply_hook(adapter) is None


def test_reply_lane_boundaries_unscoped_idle_helper_subagent_and_continuation(hud):
    """R8.4 S1-S6: subagent refused, unscoped no-op, idle no-op, helper-only publish
    no-op, sibling hook card isolated, Stop-hook continuation resumes on main tool."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    # R8.4 S2: unscoped adapter makes zero reply-lane requests.
    FakeHud.no_session = True
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            hook_event(adapter, "UserPromptSubmit")
            assert run_reply_hook(adapter) is None
            assert not any(r["body"].get("id") == "tze-hud-replies" for r in FakeHud.requests)

    FakeHud.no_session = False
    FakeHud.requests.clear()
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            # R8.4 S3 & S4: no publish + idle -> zero reply-lane requests.
            hook_event(adapter, "UserPromptSubmit")
            adapter.wait_for(active=True, idle=True)
            assert not any(r["body"].get("id") == "tze-hud-replies" for r in FakeHud.requests)
            # Helper-process publish does not pass through adapter -> still zero lane requests.
            env = {**os.environ, "HOME": str(home)}
            env.pop("HUD_HOST", None)
            helper = subprocess.run(
                [sys.executable, str(PORTAL_CLIENT), "publish", "--id", "h1", "--text", "helper"],
                capture_output=True, text=True, env=env, timeout=10,
            )
            assert helper.returncode == 0
            assert run_reply_hook(adapter) is None
            assert not any(r["body"].get("id") == "tze-hud-replies" for r in FakeHud.requests)

            # Now publish through adapter, end turn (Stop): R8.4 S3 idle does not poll.
            publish_portal(adapter)
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")
            hook_event(adapter, "Stop", last_assistant_message=None)
            adapter.wait_for(active=False, published=True, idle=True)
            lane_count = sum(r["body"].get("id") == "tze-hud-replies" for r in FakeHud.requests)
            push_input("session-1", {"id": "idle-1", "s": "portal:main", "text": "while idle"})
            assert run_reply_hook(adapter) is None
            assert sum(r["body"].get("id") == "tze-hud-replies" for r in FakeHud.requests) == lane_count

            # R8.4 S6: Stop-hook continuation resumes via main PreToolUse (new prompt, no UserPromptSubmit).
            hook_event(adapter, "PreToolUse", prompt_id="22222222-2222-3333-4444-555555555555",
                       tool_name="Read", tool_use_id="tool-1")
            # R8.4 S1: subagent PostToolBatch with "agent_id": gets nothing while reply is pending.
            adapter.wait_for(cached=["idle-1"])
            assert run_reply_hook(adapter, b'{"agent_id":"sub","tool_calls":[]}') is None
            got = run_reply_hook(adapter)
            assert "while idle" in got["hookSpecificOutput"]["additionalContext"]

            # R8.4 S5: sibling hook card answer reaches only card caller, never primary reply hook.
            with card_peer(adapter) as peer:
                assert receive_card(peer)["ok"] is True
                sibling, card = wait_card()
                deliver_card_action(sibling, "question", "sib-ans", card["content"]["actions"][0]["callback_id"])
                assert receive_card(peer) == {"end": "answer", "index": 0}
            assert run_reply_hook(adapter) is None


def test_reply_lane_interruptions_unreachable_restart_clear_compact_and_esc(hud):
    """R8.5 S1-S2, S4-S6: HUD unreachable delivers cached & retries on next batch;
    404+reinit drops old state; /clear clears mirror & resets previewed while delivering
    other unacked replies; compact preserves state; Esc+new prompt delivers unacked."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, mirror=True, observe=True) as adapter:
            adapter.ready()
            publish_portal(adapter, "pub-other", "portal:other")
            hook_event(adapter, "UserPromptSubmit")
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")

            # R8.5 S1: read two batches worth, then make HUD drop lane requests.
            push_input(
                "session-1",
                {"id": "u1", "s": "portal:other", "text": "A" * 1500},
                {"id": "u2", "s": "portal:other", "text": "B" * 1500},
            )
            adapter.wait_for(cached=["u1", "u2"])
            FakeHud.modes["tze-hud-replies"] = "drop"
            b1 = run_reply_hook(adapter)
            assert "A" * 1500 in b1["hookSpecificOutput"]["additionalContext"]
            # Cached u2 still arrives even while HUD is unreachable!
            adapter.wait_for(unacked=["u1"], cached=["u2"], idle=True)
            b2 = run_reply_hook(adapter)
            assert "B" * 1500 in b2["hookSpecificOutput"]["additionalContext"]
            # Wait for the post-batch ACK attempt for b2 (carrying u1+u2), then confirm no timer spin-loop.
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies"
                      and {"u1", "u2"} <= set(r["body"]["params"]["arguments"].get("ack") or []))
            # A selector with no deadline and no worker cannot spin a retry.
            adapter.wait_for(unacked=["u1", "u2"], idle=True)
            del FakeHud.modes["tze-hud-replies"]
            assert run_reply_hook(adapter) is None
            # The earlier dropped request also had these IDs. Require actual removal.
            wait_acked("u1", "u2")

            # R8.5 S5: compact (SessionStart source=compact dropped by portal_hook) keeps state untouched.
            push_input("session-1", {"id": "c-big", "s": "portal:other", "text": "X" * 2500})
            adapter.wait_for(cached=["c-big"])
            assert "first 512 of 2500" in run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"]
            hook_event(adapter, "SessionStart", source="compact")
            assert run_reply_hook(adapter) is None

            # R8.5 S4: /clear clears mirrored portal & resets previewed; other unacked arrives once on new turn.
            push_input("session-1", {"id": "m-clr", "s": "portal:fixture", "text": "mirrored reply"})
            hook_event(adapter, "SessionEnd", reason="clear")
            adapter.wait_for(active=False, idle=True, published=True)
            assert "m-clr" not in [item["id"] for item in FakeHud.inputs["session-1"]]
            hook_event(adapter, "SessionStart", session_id="fixture-2", source="clear")
            hook_event(adapter, "UserPromptSubmit", session_id="fixture-2",
                       prompt_id="33333333-2222-3333-4444-555555555555")
            # Previewed reset at /clear -> c-big previews again; mirrored m-clr was cleared by hud_clear.
            adapter.wait_for(cached=["c-big"])
            after_clear = run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"]
            assert "first 512 of 2500" in after_clear and "mirrored reply" not in after_clear
            # The preview starts a poll that still sees c-big. Reap its
            # suppressed result before the model ACK and new prompt.
            adapter.wait_for(cached=[], polling=True)
            adapter.wait_for(cached=[], idle=True)

            # R8.5 S6: Esc (no Stop) + new prompt delivers unacked reply on new turn's first batch.
            adapter.send("tools/call", "ack-cbig", {"name": "hud_input", "arguments": {"ack": ["c-big"], "wait_ms": 0}})
            adapter.receive()
            push_input("session-1", {"id": "esc-1", "s": "portal:other", "text": "after esc"})
            hook_event(adapter, "UserPromptSubmit", session_id="fixture-2",
                       prompt_id="44444444-2222-3333-4444-555555555555")
            adapter.wait_for(cached=["esc-1"], prompt="44444444-2222-3333-4444-555555555555")
            assert "after esc" in run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"]

            # R8.5 S2: HUD restart (404 + reinit) drops old cache, pending ACKs, and previewed ids.
            push_input("session-1", {"id": "old-1", "s": "portal:other", "text": "stale from s1"})
            adapter.wait_for(cached=["old-1"])
            with FakeHud.condition:
                FakeHud.sessions.clear()
                FakeHud.condition.notify_all()
            adapter.send("ping", "trigger-404")
            assert adapter.receive() == {"jsonrpc": "2.0", "id": "trigger-404", "result": {}}
            assert run_reply_hook(adapter) is None
            # New reply on session-2 arrives cleanly.
            push_input("session-2", {"id": "new-1", "s": "portal:other", "text": "fresh on s2"})
            adapter.wait_for(cached=["new-1"])
            assert "fresh on s2" in run_reply_hook(adapter)["hookSpecificOutput"]["additionalContext"]


def test_reply_lane_aborts_inflight_poll_when_waiter_starts_and_survives_unhashable_ack(hud):
    """Regression: an in-flight reply-lane hud_input is aborted once .waiter appears
    so it cannot race the waiter's unlink and double-deliver; unhashable model ack
    items (e.g. dicts) never crash augment_model_input or observe_model_input."""
    host, home = hud
    pair_for_adapter(host, home)
    FakeHud.reply_mode = True
    with tempfile.TemporaryDirectory(prefix="hud-reply-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, observe=True) as adapter:
            adapter.ready()
            publish_portal(adapter)
            hook_event(adapter, "UserPromptSubmit")
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies")

            # Waiter appears while reply lane's 50s hud_input is in flight:
            # query() / start() must abort the in-flight worker so that after the
            # waiter consumes the item and unlinks .waiter, no stale worker can
            # return the consumed item and double-deliver it.
            lease = home / ".config" / "tze-hud" / "sessions" / f"{os.getpid()}.waiter"
            lease.write_text(f"{os.getpid()}\n")
            lease.chmod(0o600)
            assert run_reply_hook(adapter) is None
            adapter.wait_for(polling=True)
            adapter.wait_for(polling=False, idle=True)
            assert not owned_children(adapter.process.pid), "in-flight reply-lane worker was not aborted"
            lease.unlink()

            # Unhashable ack entry while unacked is non-empty must not crash the adapter.
            push_input("session-1", {"id": "u-bad", "s": "portal:main", "text": "keep alive"})
            assert run_reply_hook(adapter) is None  # triggers lane poll to read u-bad
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies"
                      and sum(x["body"].get("id") == "tze-hud-replies" for x in FakeHud.requests) >= 2)
            adapter.wait_for(cached=["u-bad"])
            FakeHud.modes["tze-hud-replies"] = "hold"
            got = run_reply_hook(adapter)
            assert "keep alive" in got["hookSpecificOutput"]["additionalContext"]
            wait_call(lambda r: r["body"].get("id") == "tze-hud-replies"
                      and r["body"]["params"]["arguments"].get("ack") == ["u-bad"])
            adapter.send("tools/call", "bad-ack", {
                "name": "hud_input",
                "arguments": {"ack": [{"id": "x"}], "wait_ms": 0},
            })
            resp = adapter.receive()
            assert resp["id"] == "bad-ack" and "result" in resp
            # Adapter stays alive and answers subsequent pings.
            adapter.send("ping", "still-alive")
            assert adapter.receive() == {"jsonrpc": "2.0", "id": "still-alive", "result": {}}
            del FakeHud.modes["tze-hud-replies"]
            FakeHud.release.set()
