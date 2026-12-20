"""The isolated hook transport uses real Linux sockets, without a HUD or PSK."""

import json
import os
import socket
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
import hud_env
import hud_hook_socket as hooks

pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="Linux hook transport")

TOOL = {
    "event": "PreToolUse", "session": "fixture",
    "prompt": "e53cb2ed-891a-4c88-9a7b-c64a41f06cf2",
    "tool": "Read", "key": "cc-tool-" + "f" * 64,
}


@pytest.fixture
def runtime(monkeypatch):
    # A short pathname keeps ordinary fixtures below the AF_UNIX limit.
    with tempfile.TemporaryDirectory(prefix="hud-hook-", dir="/tmp") as directory:
        monkeypatch.setenv("XDG_RUNTIME_DIR", directory)
        yield Path(directory) / "tze-hud"


def run_sender():
    return subprocess.run([
        sys.executable, "-c",
        "import sys; sys.path.insert(0, sys.argv[1]); "
        "import json, hud_env, hud_hook_socket; "
        "hud_env.adapter_key = lambda *_: (_ for _ in ()).throw(AssertionError('PSK used')); "
        "hud_hook_socket.send_event(json.loads(sys.argv[2]))",
        str(SCRIPTS), json.dumps(TOOL),
    ], capture_output=True, timeout=2)


def assert_silent(result):
    assert (result.returncode, result.stdout, result.stderr) == (0, b"", b"")


def test_sender_uses_parent_pid_with_one_packet(runtime):
    listener = hooks.HookListener.open(os.getpid())
    assert listener is not None
    try:
        assert listener.path.parent == runtime
        assert stat.S_IMODE(listener.path.stat().st_mode) == 0o600
        assert_silent(run_sender())
        peer, _ = listener.socket.accept()
        with peer:
            assert hooks.receive_event(peer) == TOOL
            assert peer.recv(1) == b""
    finally:
        listener.close()
    assert not listener.path.exists()


def test_sender_closes_foreign_uid_without_sending(runtime, monkeypatch):
    owner = os.getpid()
    listener = hooks.HookListener.open(owner)
    assert listener is not None
    listener.socket.settimeout(2.0)
    try:
        monkeypatch.setattr(hooks.os, "getppid", lambda: owner)
        monkeypatch.setattr(hooks, "peer_uid", lambda _: os.getuid() + 1)
        hooks.send_event(TOOL)
        peer, _ = listener.socket.accept()
        with peer:
            peer.settimeout(1)
            assert peer.recv(1) == b""
    finally:
        listener.close()


def test_documented_hooks_are_direct_exec():
    guide = SCRIPTS.parents[1] / "hud-projection" / "references" / "claude-code-hooks.md"
    example = guide.read_text(encoding="utf-8").split("```json\n", 1)[1].split("```", 1)[0]
    events = json.loads(example)["hooks"]
    assert set(events) == {
        "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse",
        "PostToolUseFailure", "PostToolBatch", "Notification", "Stop", "SessionEnd",
    }
    for name, rules in events.items():
        for rule in rules:
            for command in rule["hooks"]:
                assert command["type"] == "command"
                assert Path(command["command"]).is_absolute()
                assert Path(command["args"][-1]).is_absolute()
                if name == "PostToolBatch":
                    assert command["args"][:2] == ["-I", "-S"]
                    assert command["args"][2].endswith("/reply_hook.py")
                    assert "async" not in command
                    assert command["timeout"] == 2
                else:
                    assert len(command["args"]) == 1
    notification, = events["Notification"]
    assert notification["matcher"] == "^(permission_prompt|idle_prompt|elicitation_dialog)$"
    command, = notification["hooks"]
    assert command["async"] is True
    assert command["timeout"] == 2


def test_documented_opt_in_permission_hook_is_direct_exec():
    guide = SCRIPTS.parents[1] / "hud-projection" / "references" / "claude-code-hooks.md"
    blocks = guide.read_text(encoding="utf-8").split("```json\n")[1:]
    assert len(blocks) >= 2
    events = json.loads(blocks[1].split("```", 1)[0])["hooks"]
    assert set(events) == {"PermissionRequest"}
    rule, = events["PermissionRequest"]
    command, = rule["hooks"]
    assert command["type"] == "command"
    assert Path(command["command"]).is_absolute()
    assert Path(command["args"][0]).is_absolute()
    assert command["args"][0].endswith("/permission_hook.py")
    assert command["timeout"] == 120
    assert command["statusMessage"]


@pytest.mark.parametrize(("extra", "expected"), [
    ({}, True),
    ({"reject_clipped": True}, True),
    ({"reject_clipped": False}, True),
    ({"ttl_ms": 5000, "reject_clipped": True}, True),
    ({"reject_clipped": 1}, False),
    ({"reject_clipped": 0}, False),
    ({"reject_clipped": "true"}, False),
    ({"reject_clipped": None}, False),
    ({"reject_clipped": True, "unknown": 1}, False),
])
def test_valid_card_reject_clipped_option(extra, expected):
    card = {"v": 1, "op": "card", "kind": "permission", "title": "Allow Bash?",
            "body": "git status", "actions": ["Allow", "Deny"], **extra}
    assert hooks.valid_card(card) is expected


def test_production_hook_strips_credential_and_ignores_raw_fields(runtime):
    hook = SCRIPTS.parents[1] / "hud-projection" / "scripts" / "portal_hook.py"
    listener = hooks.HookListener.open(os.getpid())
    assert listener is not None
    try:
        raw = {"hook_event_name": "Stop", "session_id": TOOL["session"],
               "prompt_id": TOOL["prompt"], "transcript_path": "private synthetic path",
               "last_assistant_message": "token=syntheticcredentialcanary"}
        assert_silent(subprocess.run([sys.executable, str(hook)], input=json.dumps(raw).encode(),
                                    capture_output=True, timeout=2))
        peer, _ = listener.socket.accept()
        with peer:
            assert hooks.receive_event(peer) == {
                "event": "Stop", "session": TOOL["session"],
                "prompt": TOOL["prompt"], "content": None,
            }
    finally:
        listener.close()


@pytest.mark.parametrize("failure", ["missing", "refusing", "would_block"])
def test_sender_drops_unavailable_packets_silently(runtime, failure):
    if failure == "missing":
        assert_silent(run_sender())
        return
    path = hud_env.runtime_socket(os.getpid(), create=True)
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as server:
        server.bind(str(path))
        if failure == "refusing":
            assert_silent(run_sender())
        else:
            server.listen(0)
            with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as holding:
                holding.connect(str(path))
                assert_silent(run_sender())
            server.setblocking(False)
            accepted, _ = server.accept()
            accepted.close()
            with pytest.raises(BlockingIOError):
                server.accept()  # The hook neither waited nor queued another peer.


@pytest.mark.parametrize("packet", [
    b"{", b"\xff", b'{"event":[],"session":"fixture"}',
    json.dumps({**TOOL, "tool_input": "unexpected"}).encode(),
    json.dumps({**TOOL, "progress": [0, 2]}).encode(),
    json.dumps({**TOOL, "event": "PostToolUse", "tool": "TodoWrite", "progress": [True, 2]}).encode(),
    json.dumps({**TOOL, "event": "PostToolUse", "tool": "TodoWrite", "progress": [3, 2]}).encode(),
    json.dumps({**TOOL, "event": "PostToolUse", "tool": "TodoWrite",
                "agent": "a" * 64, "progress": [1, 2]}).encode(),
    b" " * (hooks.MAX_PACKET + 1),
])
def test_rejects_invalid_packet(packet):
    sender, receiver = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    with sender, receiver:
        sender.send(packet)
        assert hooks.receive_event(receiver) is None


def test_foreign_uid_is_rejected_without_reading_a_packet(monkeypatch):
    sender, receiver = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    with sender, receiver:
        monkeypatch.setattr(hooks, "peer_uid", lambda _: os.getuid() + 1)
        assert hooks.receive_event(receiver) is None


def test_connected_peer_without_data_does_not_block():
    sender, receiver = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    with sender, receiver:
        with pytest.raises(BlockingIOError):
            hooks.receive_event(receiver)


@pytest.mark.parametrize("kind", ["symlink", "mode", "owner", "length"])
def test_listener_does_not_use_unsafe_path(runtime, kind, monkeypatch):
    if kind == "symlink":
        destination = runtime.with_name("other")
        destination.mkdir(mode=0o700)
        runtime.symlink_to(destination, target_is_directory=True)
    elif kind == "mode":
        runtime.mkdir()
        runtime.chmod(0o750)
    elif kind == "owner":
        runtime.mkdir(mode=0o700)
        lstat = Path.lstat

        def wrong_owner(path):
            result = lstat(path)
            if path == runtime:
                values = list(result)
                values[stat.ST_UID] += 1
                return os.stat_result(values)
            return result

        monkeypatch.setattr(Path, "lstat", wrong_owner)
    else:
        padding = "é" * (108 // 2)
        long_dir = runtime.parent / padding
        long_dir.mkdir(mode=0o700)
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(long_dir))
        runtime = long_dir / "tze-hud"
    assert hooks.HookListener.open(os.getpid()) is None
    assert not (runtime / f"claude-{os.getpid()}.sock").exists()


def test_close_preserves_replacement_socket(runtime):
    original = hooks.HookListener.open(os.getpid())
    replacement = hooks.HookListener.open(os.getpid())
    assert original is not None and replacement is not None
    try:
        original.close()
        assert replacement.path.stat().st_ino == replacement.inode
        assert_silent(run_sender())
        peer, _ = replacement.socket.accept()
        with peer:
            assert hooks.receive_event(peer) == TOOL
    finally:
        replacement.close()


def test_startup_sweep_removes_only_sixteen_dead_sockets(runtime, monkeypatch):
    runtime.mkdir(mode=0o700)
    dead = [runtime / f"claude-{pid}.sock" for pid in range(10001, 10021)]
    main = os.getpid()
    live = runtime / "claude-10000.sock"
    ordinary = runtime / "claude-10021.sock"
    ordinary.touch()
    for path in [*dead, live]:
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as server:
            server.bind(str(path))

    def check_pid(pid, signal):
        assert signal == 0
        if pid not in {main, 10000}:
            raise ProcessLookupError

    monkeypatch.setattr(os, "kill", check_pid)
    listener = hooks.HookListener.open(main)
    assert listener is not None
    try:
        assert sum(path.exists() for path in dead) == 4
        assert live.exists() and ordinary.is_file()
    finally:
        listener.close()


REPLY_HOOK = SCRIPTS.parents[1] / "hud-projection" / "scripts" / "reply_hook.py"


def load_reply_hook():
    import importlib.util
    spec = importlib.util.spec_from_file_location("reply_hook_mod", REPLY_HOOK)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_reply_hook_import_guard():
    import ast
    tree = ast.parse(REPLY_HOOK.read_text(encoding="utf-8"))
    imported = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module)
    assert imported <= {"_socket", "os", "sys", "time"}


@pytest.mark.parametrize(("msg", "expected"), [
    ({"v": 1, "op": "replies"}, True),
    ({"v": 1, "op": "took", "t": "0123456789abcdef"}, True),
    ({"v": 2, "op": "replies"}, False),
    ({"v": True, "op": "replies"}, False),
    ({"v": 1, "op": "replies", "extra": 1}, False),
    ({"v": 1, "op": "took", "t": "0123456789ABCDEF"}, False),
    ({"v": 1, "op": "took", "t": "short"}, False),
    ({"v": 1, "op": "took"}, False),
    ({"v": 1, "op": "other"}, False),
])
def test_valid_reply_and_receive_event_gating(msg, expected):
    assert hooks.valid_reply(msg) is expected
    sender, receiver = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    with sender, receiver:
        sender.send(json.dumps(msg).encode())
        assert hooks.receive_event(receiver) is None
    sender, receiver = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    with sender, receiver:
        sender.send(json.dumps(msg).encode())
        assert hooks.receive_event(receiver, allow_reply=True) == (msg if expected else None)


@pytest.mark.parametrize("case", ["owned", "fallback", "foreign-xdg", "wrong-mode", "symlink", "long"])
def test_reply_hook_runtime_socket_parity(tmp_path, monkeypatch, case):
    mod = load_reply_hook()
    home = tmp_path / "h"
    home.mkdir(mode=0o700)
    monkeypatch.setenv("HOME", str(home))
    pid = os.getpid()
    if case == "owned":
        xdg = tmp_path / "xdg"
        xdg.mkdir(mode=0o700)
        (xdg / "tze-hud").mkdir(mode=0o700)
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(xdg) + "/")
    elif case == "fallback":
        monkeypatch.delenv("XDG_RUNTIME_DIR", raising=False)
        (home / ".cache" / "tze-hud" / "run").mkdir(parents=True)
        (home / ".cache" / "tze-hud" / "run").chmod(0o700)
    elif case == "foreign-xdg":
        xdg = tmp_path / "fxdg"
        xdg.mkdir(mode=0o700)
        (home / ".cache" / "tze-hud" / "run").mkdir(parents=True)
        (home / ".cache" / "tze-hud" / "run").chmod(0o700)
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(xdg))
        orig_lstat = os.lstat
        orig_path_lstat = Path.lstat

        def fake_lstat(path):
            st = orig_lstat(path)
            if Path(path) == xdg:
                vals = list(st)
                vals[stat.ST_UID] += 1
                return os.stat_result(vals)
            return st

        monkeypatch.setattr(os, "lstat", fake_lstat)
        monkeypatch.setattr(Path, "lstat", lambda p: fake_lstat(p) if p == xdg else orig_path_lstat(p))
    elif case == "wrong-mode":
        xdg = tmp_path / "wxdg"
        xdg.mkdir(mode=0o700)
        (xdg / "tze-hud").mkdir(mode=0o750)
        (xdg / "tze-hud").chmod(0o750)
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(xdg))
    elif case == "symlink":
        xdg = tmp_path / "sxdg"
        xdg.mkdir(mode=0o700)
        real = tmp_path / "real"
        real.mkdir(mode=0o700)
        (xdg / "tze-hud").symlink_to(real, target_is_directory=True)
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(xdg))
    else:
        long_dir = tmp_path / ("x" * 95)
        long_dir.mkdir(mode=0o700)
        (long_dir / "tze-hud").mkdir(mode=0o700)
        monkeypatch.setenv("XDG_RUNTIME_DIR", str(long_dir))
    expected = hud_env.runtime_socket(pid)
    actual = mod.runtime_socket(pid)
    assert actual == (None if expected is None else str(expected))


def test_reply_hook_foreign_uid_refused(runtime, monkeypatch, capsys):
    import io
    mod = load_reply_hook()
    owner = os.getpid()
    listener = hooks.HookListener.open(owner)
    assert listener is not None
    listener.socket.settimeout(2.0)
    try:
        monkeypatch.setattr(mod.sys, "argv", [str(REPLY_HOOK)])
        monkeypatch.setattr(mod.os, "getppid", lambda: owner)
        # Foreign peer UID prints nothing and sends nothing.
        monkeypatch.setattr(mod, "peer_uid", lambda _: os.getuid() + 1)
        monkeypatch.setattr(mod.sys, "stdin", type("S", (), {"buffer": io.BytesIO(b"{}")})())
        mod.main()
        assert capsys.readouterr().out == ""
        peer, _ = listener.socket.accept()
        with peer:
            peer.settimeout(0.5)
            assert peer.recv(1) == b""
    finally:
        listener.close()


@pytest.mark.parametrize("read_at, took_at, timeouts, delivered", [
    (0.015, 0.016, [], False),       # No receive budget left.
    (0.014, 0.040, [0.001], False),  # The confirmation deadline is exclusive.
    (0.014, 0.039999, [0.001], True),
])
def test_reply_hook_deadlines(runtime, monkeypatch, capsys, read_at, took_at, timeouts, delivered):
    import io
    from types import SimpleNamespace

    mod = load_reply_hook()
    listener = hooks.HookListener.open(os.getpid())
    assert listener is not None
    server = None
    reads = []

    class Peer(mod._socket.socket):
        def connect(self, address):
            nonlocal server
            super().connect(address)
            server, _ = listener.socket.accept()
            server.settimeout(2)

        def recv(self, size):
            # Queue the response before the real read. The remaining
            # receive budget is observable without racing a server thread.
            reads.append(self.gettimeout())
            server.sendall(b'0123456789abcdef\n{"ok":true}')
            return super().recv(size)

    try:
        ticks = iter([0, read_at, took_at])
        monkeypatch.setattr(mod, "time", SimpleNamespace(monotonic=ticks.__next__))
        monkeypatch.setattr(mod._socket, "socket", Peer)
        monkeypatch.setattr(mod.os, "getppid", os.getpid)
        monkeypatch.setattr(mod.sys, "argv", [str(REPLY_HOOK)])
        monkeypatch.setattr(mod.sys, "stdin", SimpleNamespace(buffer=io.BytesIO(b"{}")))
        mod.main()
        assert reads == pytest.approx(timeouts)
        assert capsys.readouterr().out == ('{"ok":true}' if delivered else "")
        assert server.recv(4096) == b'{"v":1,"op":"replies"}'
        if delivered:
            assert server.recv(4096) == b'{"v":1,"op":"took","t":"0123456789abcdef"}'
        assert server.recv(1) == b""
    finally:
        if server is not None:
            server.close()
        listener.close()


def test_reply_hook_exchange_subagent_and_timeout_bounds(runtime):
    from concurrent.futures import ThreadPoolExecutor

    listener = hooks.HookListener.open(os.getpid())
    assert listener is not None
    try:
        # Subagent payload containing "agent_id": never connects and emits nothing.
        res = subprocess.run(
            [sys.executable, "-I", "-S", str(REPLY_HOOK)],
            input=b'{"tool_calls":[],"agent_id":"sub-1"}',
            capture_output=True, timeout=2,
        )
        assert_silent(res)
        with pytest.raises(BlockingIOError):
            listener.socket.accept()
        listener.socket.settimeout(3)

        # Happy path: receives exact stdout JSON and sends `took`.
        expected_out = b'{"hookSpecificOutput":{"hookEventName":"PostToolBatch","additionalContext":"hi"}}'
        token = b"a1b2c3d4e5f60708"
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(
                subprocess.run,
                [sys.executable, "-I", "-S", str(Path(__file__).with_name("adapter_fixture.py")), "--reply-hook"],
                input=b'{"tool_calls":[]}', capture_output=True, timeout=5,
            )
            conn, _ = listener.socket.accept()
            with conn:
                conn.settimeout(3)
                assert hooks.receive_event(conn, allow_reply=True) == {"v": 1, "op": "replies"}
                conn.sendall(token + b"\n" + expected_out)
                assert hooks.receive_event(conn, allow_reply=True) == {"v": 1, "op": "took", "t": token.decode()}
            res = pending.result()
        assert res.returncode == 0 and res.stdout == expected_out and res.stderr == b""

        # Withhold the answer until the hook itself signals expiry by
        # closing its socket. A late reply must never produce a `took`.
        res = subprocess.run(
            [sys.executable, "-I", "-S", str(REPLY_HOOK)],
            input=b"{}", capture_output=True, timeout=3,
        )
        assert_silent(res)
        conn, _ = listener.socket.accept()
        with conn:
            conn.settimeout(3)
            assert conn.recv(4096) == b'{"v":1,"op":"replies"}'
            assert conn.recv(4096) == b""
            with pytest.raises(BrokenPipeError):
                conn.sendall(token + b"\n" + expected_out)
    finally:
        listener.close()
