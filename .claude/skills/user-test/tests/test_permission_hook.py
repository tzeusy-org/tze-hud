"""Hermetic tests for opt-in Claude Code PermissionRequest HUD cards (REQ-perm-prompt-001..009)."""

import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path

import pytest

TESTS_DIR = Path(__file__).resolve().parent
HOOK_SCRIPTS = Path(__file__).resolve().parents[2] / "hud-projection" / "scripts"
USER_TEST_SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
for _path in (TESTS_DIR, HOOK_SCRIPTS, USER_TEST_SCRIPTS):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

import permission_hook
import portal_hook
from card_hook_fixture import observed_card_hook
from test_hud_pair import (  # noqa: F401 - re-export hud fixture
    AdapterProcess,
    FakeHud,
    card_calls,
    deliver_card_action,
    hud,
    hook_listener,
    hook_process,
    pair_for_adapter,
    wait_call,
    wait_card,
)

PERM_HOOK = HOOK_SCRIPTS / "permission_hook.py"

pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="Linux hook transport")


def slice1_payload(tool_name, tool_input, **extra):
    """Sanitized Claude Code 2.1.333 PermissionRequest stdin shape (no tool_use_id)."""
    payload = {
        "session_id": "fixture-session-01",
        "transcript_path": "/tmp/fixture-transcript.jsonl",
        "cwd": "/tmp/fixture-workspace",
        "prompt_id": "e53cb2ed-891a-4c88-9a7b-c64a41f06cf2",
        "permission_mode": "default",
        "effort": "high",
        "hook_event_name": "PermissionRequest",
        "tool_name": tool_name,
        "tool_input": tool_input,
        "permission_suggestions": [],
    }
    payload.update(extra)
    return payload


def run_hook(payload, *, env=None, args=(), raw_bytes=None, timeout=5):
    data = raw_bytes if raw_bytes is not None else json.dumps(payload).encode("utf-8")
    return subprocess.run(
        [sys.executable, str(PERM_HOOK), *args],
        input=data,
        capture_output=True,
        timeout=timeout,
        env=env,
    )


def spawn_hook(payload, *, env, args=()):
    proc = subprocess.Popen(
        [sys.executable, str(PERM_HOOK), *args],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    proc.stdin.write(json.dumps(payload).encode("utf-8"))
    proc.stdin.close()
    proc.stdin = None
    return proc


def assert_fallback(result):
    assert (result.returncode, result.stdout, result.stderr) == (0, b"", b"")


def _observe_fallback(report, answer_at):
    """Run in the hook subprocess. Observe actual socket waits and the terminal result."""
    import socket

    # Start, arm admission, receive it after 250 ms, then arm the answer wait.
    ticks = iter((100.0, 100.0, 100.25))
    answer_at = 100.0 + float(answer_at)
    monotonic = time.monotonic

    def clock():
        if sys._getframe(1).f_code is portal_hook.request_card.__code__:
            return next(ticks, answer_at)
        return monotonic()

    time.monotonic = clock
    events = []

    def observe(frame, event, value):
        if event == "return" and frame.f_code is portal_hook.request_card.__code__:
            events.append(value)
        if event == "return" and frame.f_code is portal_hook.receive_card_reply.__code__:
            if isinstance(value, dict) and "end" in value:
                events.append(["packet", value["end"]])
        if event == "c_call" and value is time.sleep:
            events.append("sleep")
        if event in ("c_return", "c_exception") and isinstance(value.__self__, socket.socket):
            if value.__name__ in ("connect", "recv", "recvmsg"):
                events.append([value.__name__, value.__self__.gettimeout(), event == "c_return"])

    sys.setprofile(observe)
    rc = permission_hook.main(["--max-wait-s", "5"])
    sys.setprofile(None)
    Path(report).write_text(json.dumps(events))
    return rc


@contextmanager
def observed_fallback(payload, env, *, answer_at=0.25):
    report = Path(env["XDG_RUNTIME_DIR"]) / "waits.json"
    code = ("import sys; sys.path.insert(0, sys.argv[1]); "
            "from test_permission_hook import _observe_fallback; "
            "raise SystemExit(_observe_fallback(*sys.argv[2:]))")
    command = [sys.executable, "-c", code, str(TESTS_DIR), str(report), str(answer_at)]
    events = []
    with hook_process(payload, env, hook=PERM_HOOK, command=command) as proc:
        yield events
        out, err = proc.communicate(timeout=8)
        assert (proc.returncode, out, err) == (0, b"", b"")
        events.extend(json.loads(report.read_text()))


# --- REQ-perm-prompt-001 & REQ-perm-prompt-009: Per-tool summaries & Slice 1 fixtures ---

@pytest.mark.parametrize(("tool_name", "tool_input", "extra", "expected_title", "expected_body"), [
    ("Bash", {"command": "git status", "description": "Check repository status"}, {}, "Allow Bash?", "git status"),
    ("Bash", {"command": "cargo check", "dangerouslyDisableSandbox": False}, {}, "Allow Bash?", "cargo check"),
    ("Write", {"file_path": "/tmp/demo.txt", "content": "hello world\nsecond line"}, {}, "Allow Write?", "/tmp/demo.txt"),
    ("Edit", {"file_path": "/tmp/demo.txt", "old_string": "a\nb", "new_string": "c", "replace_all": False}, {}, "Allow Edit?", "/tmp/demo.txt"),
    ("MultiEdit", {"file_path": "/tmp/multi.py", "edits": [{"old_string": "a", "new_string": "b"}]}, {}, "Allow MultiEdit?", "/tmp/multi.py"),
    ("NotebookEdit", {"notebook_path": "/tmp/nb.ipynb", "new_source": "x = 1"}, {}, "Allow NotebookEdit?", "/tmp/nb.ipynb"),
    ("NotebookEdit", {"file_path": "/tmp/nb2.ipynb"}, {}, "Allow NotebookEdit?", "/tmp/nb2.ipynb"),
    ("Read", {"file_path": "/tmp/readme.md", "offset": 1, "limit": 20}, {}, "Allow Read?", "/tmp/readme.md"),
    ("Glob", {"pattern": "**/*.rs", "path": "crates"}, {}, "Allow Glob?", "**/*.rs in crates"),
    ("Glob", {"pattern": "*.toml"}, {}, "Allow Glob?", "*.toml"),
    ("Grep", {"pattern": "TODO", "path": "src"}, {}, "Allow Grep?", "TODO in src"),
    ("Grep", {"pattern": "FIXME"}, {}, "Allow Grep?", "FIXME"),
    ("WebFetch", {"url": "https://example.com/docs", "prompt": "summarize"}, {"agent_id": "sub1", "agent_type": "research"}, "Allow WebFetch?", "https://example.com/docs"),
    ("WebFetch", {"url": "https://example.com:8443/path@v2", "prompt": "read"}, {}, "Allow WebFetch?", "https://example.com:8443/path@v2"),
    ("WebSearch", {"query": "wgpu 24 release notes"}, {}, "Allow WebSearch?", "wgpu 24 release notes"),
    ("mcp__probe__ping", {"label": "ok"}, {"mcp_server": "probe"}, "Allow MCP probe/ping?", "label=ok"),
    ("mcp__probe__status", {}, {"mcp_server": "probe"}, "Allow MCP probe/status?", "(no arguments)"),
    ("mcp__srv__do__thing", {"b": 2, "a": True, "c": None, "d": 1.5}, {}, "Allow MCP srv/do__thing?", "a=True, b=2, c=None, d=1.5"),
    ("CustomTool", {"target": "alpha"}, {}, "Allow CustomTool?", "target=alpha"),
    ("mcp__broken", {"x": "1"}, {}, "Allow mcp__broken?", "x=1"),
])
def test_format_card_slice1_and_per_tool_summaries(tool_name, tool_input, extra, expected_title, expected_body):
    # REQ-perm-prompt-001
    card = permission_hook.format_card(slice1_payload(tool_name, tool_input, **extra))
    assert card == (expected_title, expected_body)


def test_format_card_exact_local_capacity_boundaries():
    # REQ-perm-prompt-006
    exact_body = "x" * permission_hook.BODY_LIMIT
    assert permission_hook.format_card(slice1_payload("Bash", {"command": exact_body})) == ("Allow Bash?", exact_body)
    assert permission_hook.format_card(slice1_payload("Bash", {"command": exact_body + "x"})) is None

    exact_tool = "T" * (permission_hook.TITLE_LIMIT - len("Allow ?"))
    assert permission_hook.format_card(slice1_payload(exact_tool, {})) == (f"Allow {exact_tool}?", "(no arguments)")
    assert permission_hook.format_card(slice1_payload(exact_tool + "Z", {})) is None


@pytest.mark.parametrize(("tool_name", "tool_input"), [
    ("Bash", {"description": "only description, no command"}),
    ("Bash", {"command": "   "}),
    ("Bash", {"command": "git status", "dangerouslyDisableSandbox": True}),
    ("Bash", {"command": "git status", "dangerouslyDisableSandbox": "yes"}),
    ("Edit", {"old_string": "a", "new_string": "b"}),
    ("Write", {"file_path": ""}),
    ("NotebookEdit", {"notebook_path": 0, "file_path": "/tmp/a.ipynb"}),
    ("Read", {}),
    ("Grep", {"pattern": 123}),
    ("WebFetch", {"prompt": "missing url"}),
    ("WebSearch", {"query": "   "}),
    ("mcp__probe__nested", {"a": {"nested": 1}}),
    ("mcp__probe__list", {"a": [1, 2]}),
    ("CustomTool", {"": "blank key"}),
])
def test_format_card_rejects_missing_unsafe_or_nested_fields(tool_name, tool_input):
    # REQ-perm-prompt-005, REQ-perm-prompt-006
    assert permission_hook.format_card(slice1_payload(tool_name, tool_input)) is None


# --- REQ-perm-prompt-005: Pre-publish credential & control-char rejection (zero socket connect) ---

@pytest.mark.parametrize("payload", [
    slice1_payload("Bash", {"command": "cat <<EOF\n-----BEGIN RSA PRIVATE KEY-----\nEOF"}),
    slice1_payload("Bash", {"command": "echo -----BEGIN PRIVATE KEY-----"}),
    slice1_payload("Bash", {"command": "curl -H 'x-key: sk-1234567890abcdef' https://example.com"}),
    slice1_payload("Bash", {"command": "export KEY=sk-ant-1234567890abcdef"}),
    slice1_payload("Bash", {"command": "git clone https://ghp_1234567890abcdef@example.com/r.git"}),
    slice1_payload("Bash", {"command": "echo gho_1234567890abcdef"}),
    slice1_payload("Bash", {"command": "echo AKIAIOSFODNN7EXAMPLE"}),
    slice1_payload("Bash", {"command": "curl -H 'Authorization: Bearer abcdef0123456789' https://example.com"}),
    slice1_payload("Bash", {"command": "curl -H 'Authorization: Basic dXNlcjpwYXNz' https://example.com"}),
    slice1_payload("Bash", {"command": "curl https://alice:s3cr3t@example.com/api"}),
    slice1_payload("WebFetch", {"url": "http://user:pass@example.com/private"}),
    slice1_payload("Bash", {"command": "app --api_key=supersecret1234"}),
    slice1_payload("Bash", {"command": "app --password=my-db-password"}),
    slice1_payload("Bash", {"command": "app --token=tok_1234567890"}),
    slice1_payload("Bash", {"command": "git status", "description": "secret=abcdefgh1234"}),
    slice1_payload("Bash", {"command": "git status", "headers": {"X-Api-Key": "supersecret1234"}}),
    slice1_payload("Bash", {"command": "git status", "env": {"PASSWORD": "my-db-password"}}),
    slice1_payload("Bash", {"command": "git status", "headers": {"Authorization": "Basic dXNlcjpwYXNz"}}),
    slice1_payload("Bash", {"command": "git status", "nested": [{"token": 12345678}]}),
    slice1_payload("Write", {"file_path": "/tmp/cfg.env", "content": "psk=1234567890abcdef"}),
    slice1_payload("Bash", {"command": "git status", "dangerouslyDisableSandbox": True}),
    slice1_payload("Bash", {"command": "git status\nrm -rf /tmp/demo"}),
    slice1_payload("Bash", {"command": "git status\rrm -rf /tmp/demo"}),
    slice1_payload("Bash", {"command": "echo a\tb"}),
    slice1_payload("Bash", {"command": "echo a\x00b"}),
    slice1_payload("Bash", {"command": "echo \x1b[31mred\x1b[0m"}),
    slice1_payload("Bash", {"command": "echo \u202e/fr- mr"}),
    slice1_payload("Bash", {"command": "echo zero\u200bwidth"}),
    slice1_payload("Bash", {"command": "echo line\u2028sep"}),
    slice1_payload("Bash\u202e", {"command": "git status"}),
    slice1_payload("Bash", {"command": "a" * 161}),
    slice1_payload("mcp__probe__deep", {"cfg": {"k": "v"}}),
])
def test_preflight_rejections_never_open_adapter_socket(payload, hook_listener):
    # REQ-perm-prompt-005, REQ-perm-prompt-006
    assert_fallback(run_hook(payload))
    with pytest.raises(BlockingIOError):
        hook_listener.socket.accept()


# --- REQ-perm-prompt-002 & REQ-perm-prompt-008: Decision encoding, CLI args & malformed stdin ---

@pytest.mark.parametrize(("ipc_result", "expected_decision"), [
    ({"end": "answer", "index": 0}, {"behavior": "allow"}),
    ({"end": "answer", "index": 1}, {"behavior": "deny", "message": "Denied from HUD"}),
])
def test_encode_decision_verified_slice1_wire_format(ipc_result, expected_decision):
    # REQ-perm-prompt-002
    encoded = permission_hook.encode_decision(ipc_result)
    assert encoded.endswith("\n")
    assert json.loads(encoded) == {
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": expected_decision,
        },
    }


@pytest.mark.parametrize("ipc_result", [
    {"end": "dismissed"},
    {"end": "expired"},
    {"end": "superseded"},
    {"end": "cancelled"},
    {"end": "clipped"},
    {"end": "error"},
    {"end": "answer", "index": 2},
    {"end": "answer", "index": -1},
    {"end": "answer", "index": False},
    {"end": "answer", "index": True},
    {"end": "answer", "index": "0"},
    {"end": "answer"},
    None,
    "allow",
])
def test_encode_decision_non_allow_deny_is_empty_fallback(ipc_result):
    # REQ-perm-prompt-002, REQ-perm-prompt-003
    assert permission_hook.encode_decision(ipc_result) == ""


@pytest.mark.parametrize(("argv", "env", "expected"), [
    ([], {}, 105),
    ([], {"TZE_HUD_PERMISSION_MAX_WAIT_S": ""}, 105),
    ([], {"TZE_HUD_PERMISSION_MAX_WAIT_S": "80"}, 80),
    (["--max-wait-s", "90"], {"TZE_HUD_PERMISSION_MAX_WAIT_S": "80"}, 90),
    (["--max-wait-s=45"], {}, 45),
    (["--max-wait-s", "2"], {}, 5),
    (["--max-wait-s", "999"], {}, 330),
    (["--max-wait-s", "0"], {}, 5),
    (["--max-wait-s", "-5"], {}, None),
    (["--max-wait-s", "abc"], {}, None),
    (["--unknown"], {}, None),
    ([], {"TZE_HUD_PERMISSION_MAX_WAIT_S": "not-an-int"}, None),
])
def test_parse_max_wait_s_bounds_and_validation(argv, env, expected):
    # REQ-perm-prompt-007
    assert permission_hook.parse_max_wait_s(argv, env) == expected


@pytest.mark.parametrize("raw_bytes", [
    b"",
    b"{not json",
    b"\xff\xfe",
    b"[]",
    b'{"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"ls","n":NaN}}',
    json.dumps({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": "ls"}}).encode(),
    json.dumps({"hook_event_name": "PermissionRequest", "tool_input": {"command": "ls"}}).encode(),
    json.dumps({"hook_event_name": "PermissionRequest", "tool_name": "Bash", "tool_input": "not-dict"}).encode(),
    b" " * (portal_hook.INPUT_LIMIT + 1),
])
def test_malformed_or_oversize_stdin_fails_closed_silently(raw_bytes):
    # REQ-perm-prompt-008
    assert_fallback(run_hook(None, raw_bytes=raw_bytes))


def test_non_linux_platform_fails_closed_without_socket(monkeypatch):
    # REQ-perm-prompt-008
    called = []
    monkeypatch.setattr(permission_hook.sys, "platform", "win32")
    monkeypatch.setattr(portal_hook, "request_card", lambda *a, **kw: called.append((a, kw)))
    assert permission_hook.main([]) == 0
    assert not called


# --- End-to-end against real AdapterProcess + FakeHud ---

@pytest.mark.parametrize(("button_index", "expected_decision"), [
    (0, {"behavior": "allow"}),
    (1, {"behavior": "deny", "message": "Denied from HUD"}),
])
def test_e2e_allow_and_deny_without_mirror(hud, button_index, expected_decision):
    # REQ-perm-prompt-001, REQ-perm-prompt-002, REQ-perm-prompt-009
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime, mirror=False) as adapter:
            adapter.ready()
            assert "TZE_HUD_MIRROR" not in adapter.env
            proc = spawn_hook(slice1_payload("Bash", {"command": "git status"}), env=adapter.env)
            try:
                sibling, card = wait_card("permission")
                assert sibling != FakeHud.parents[sibling]
                assert card["surface"] == "zone:notification-area"
                assert card["key"] == "permission"
                assert card["content"]["title"] == "Allow Bash?"
                assert card["content"]["body"] == "git status"
                assert [a["label"] for a in card["content"]["actions"]] == ["Allow", "Deny"]
                publish_args = card_calls("hud_publish")[-1]["body"]["params"]["arguments"]
                assert "ttl_ms" not in publish_args
                assert "reject_clipped" not in publish_args
                action = card["content"]["actions"][button_index]["callback_id"]
                deliver_card_action(sibling, "permission", "act-1", action)
                deliver_card_action(sibling, "permission", "act-1", action)
                out, err = proc.communicate(timeout=3)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=2)
            assert (proc.returncode, err) == (0, b"")
            assert json.loads(out) == {
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": expected_decision,
                },
            }
            assert not card_calls("hud_clear")


@pytest.mark.parametrize("mode", ["dismiss", "expired", "refused", "no-socket"])
def test_e2e_dismiss_expiry_refusal_and_missing_socket_fallback(hud, mode):
    # REQ-perm-prompt-003
    host, home = hud
    command = "git status canary-cmd-secret" if mode == "refused" else "git status"
    payload = slice1_payload("Bash", {"command": command})
    if mode == "no-socket":
        with tempfile.TemporaryDirectory(prefix="hud-nosock-") as runtime:
            (Path(runtime) / "tze-hud").mkdir(mode=0o700)
            env = {**os.environ, "XDG_RUNTIME_DIR": runtime}
            with observed_fallback(payload, env) as events:
                pass
            assert events == [["connect", 0, False], {"end": "error"}]
        return
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            FakeHud.card_refusal = mode == "refused"
            if mode == "expired":
                FakeHud.card_default_ttl_ms = 120
            with observed_fallback(payload, adapter.env) as events:
                if mode != "refused":
                    sibling, _ = wait_card("permission")
                    if mode == "dismiss":
                        deliver_card_action(sibling, "permission", "d1", "dismiss", kind="dismiss")
                    else:
                        with FakeHud.condition:
                            FakeHud.card_slots[sibling].pop("permission")
            # A refused admission has no answer wait. Expiry and dismissal
            # must arrive as actual packets, before the hook's own timeout.
            assert events[:2] == [["connect", 0, True], ["recv", 1, True]]
            assert len(card_calls("hud_publish")) == 1 and not card_calls("hud_clear")
            if mode == "refused":
                assert events[2:] == [["packet", "error"], {"end": "error"}]
                assert not card_calls("hud_input")
            else:
                end = "dismissed" if mode == "dismiss" else "expired"
                assert events[2:] == [["recv", 4.75, True], ["packet", end], {"end": end}]
                if mode == "expired":
                    assert card_calls("hud_surfaces")[-1]["session"] == sibling
                    assert any(call["body"]["params"]["arguments"] == {"wait_ms": 0, "ack": []}
                               for call in card_calls("hud_input") if call["session"] == sibling)
        if mode == "refused":
            assert "canary-cmd-secret" not in adapter.stderr
            assert FakeHud.last_psk not in adapter.stderr


@pytest.mark.parametrize("stale_dismiss", [False, True])
def test_e2e_option_d_replacement_isolation(hud, stale_dismiss):
    # REQ-perm-prompt-004
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            first = spawn_hook(slice1_payload("Bash", {"command": "echo first"}), env=adapter.env)
            sibling, first_card = wait_card("permission")
            first_allow = first_card["content"]["actions"][0]["callback_id"]
            second = spawn_hook(slice1_payload("Bash", {"command": "echo second"}), env=adapter.env)
            with FakeHud.condition:
                assert FakeHud.condition.wait_for(
                    lambda: FakeHud.card_slots.get(sibling, {}).get("permission", {})
                    .get("content", {}).get("body") == "echo second",
                    3,
                )
                second_allow = FakeHud.card_slots[sibling]["permission"]["content"]["actions"][0]["callback_id"]
            out1, err1 = first.communicate(timeout=3)
            assert (first.returncode, out1, err1) == (0, b"", b"")
            if stale_dismiss:
                deliver_card_action(sibling, "permission", "stale-x", "dismiss", kind="dismiss")
                out2, err2 = second.communicate(timeout=3)
                assert (second.returncode, out2, err2) == (0, b"", b"")
            else:
                deliver_card_action(sibling, "permission", "stale-a", first_allow)
                wait_call(lambda e: "stale-a" in e["body"].get("params", {}).get("arguments", {}).get("ack", []))
                assert second.poll() is None
                deliver_card_action(sibling, "permission", "live-b", second_allow)
                out2, err2 = second.communicate(timeout=3)
                assert (second.returncode, err2) == (0, b"")
                assert json.loads(out2)["hookSpecificOutput"]["decision"] == {"behavior": "allow"}


@pytest.mark.parametrize("clipped", [{"body": 42}, {"title": 8}, {"actions": 3}, ["body"]])
def test_e2e_runtime_clipped_clears_and_falls_back(hud, clipped):
    # REQ-perm-prompt-006
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            FakeHud.card_clipped = clipped
            result = run_hook(slice1_payload("Bash", {"command": "git status --short"}), env=adapter.env)
            assert_fallback(result)
            clear = wait_call(lambda e: e["body"].get("params", {}).get("name") == "hud_clear")
            assert clear["body"]["params"]["arguments"] == {
                "surface": "zone:notification-area", "key": "permission",
            }


def test_request_card_returns_clipped_on_first_packet_and_rejects_non_bool(hud):
    # REQ-perm-prompt-006
    assert portal_hook.request_card(
        "permission", "Allow Bash?", "git status", ["Allow", "Deny"],
        timeout_ms=1000, reject_clipped=1,
    ) == {"end": "error"}
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            FakeHud.card_clipped = {"body": 12}
            cmd = [
                sys.executable, "-c",
                "import json, sys; sys.path.insert(0, sys.argv[1]); import portal_hook; "
                "print(json.dumps(portal_hook.request_card('permission', 'Allow Bash?', 'git status', "
                "['Allow', 'Deny'], timeout_ms=4000, ttl_ms=None, reject_clipped=True)))",
                str(HOOK_SCRIPTS),
            ]
            out = subprocess.run(cmd, env=adapter.env, capture_output=True, timeout=3)
            assert (out.returncode, out.stderr, json.loads(out.stdout)) == (0, b"", {"end": "clipped"})


def test_e2e_lock_freeze_and_press_grace_rearm_delivers_allow(hud):
    # REQ-perm-prompt-007
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            FakeHud.card_default_ttl_ms = 150
            proc = spawn_hook(slice1_payload("Bash", {"command": "git status"}), env=adapter.env)
            sibling, card = wait_card("permission")
            # Slot remains held past initial deadline -> CardLane inspects hud_surfaces and rearms.
            wait_call(lambda e: e["body"].get("params", {}).get("name") == "hud_surfaces")
            assert proc.poll() is None
            deliver_card_action(sibling, "permission", "post-unlock", card["content"]["actions"][0]["callback_id"])
            out, err = proc.communicate(timeout=3)
            assert (proc.returncode, err) == (0, b"")
            assert json.loads(out)["hookSpecificOutput"]["decision"] == {"behavior": "allow"}
            assert not card_calls("hud_clear")


@pytest.mark.parametrize("sig", [signal.SIGTERM, signal.SIGINT])
def test_e2e_signal_closes_socket_clears_card_and_falls_back(hud, sig):
    # REQ-perm-prompt-007
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            request = slice1_payload("Bash", {"command": "git status"})
            with observed_card_hook(PERM_HOOK, request, adapter.env) as (proc, wait):
                sibling, _ = wait_card("permission")
                assert wait() > 1  # The hook accepted admission and armed the answer wait.
                proc.send_signal(sig)
                out, err = proc.communicate(timeout=3)
                assert (proc.returncode, out, err) == (0, b"", b"")
            clear = wait_call(lambda e: e["body"].get("params", {}).get("name") == "hud_clear")
            assert clear["session"] == sibling
            assert clear["body"]["params"]["arguments"] == {
                "surface": "zone:notification-area", "key": "permission",
            }
            with FakeHud.condition:
                assert FakeHud.condition.wait_for(
                    lambda: "permission" not in FakeHud.card_slots.get(sibling, {}), 3,
                )
        assert len(card_calls("hud_publish")) == len(card_calls("hud_clear")) == 1


def test_e2e_wall_clock_ceiling_clears_card_before_hook_timeout(hud):
    # REQ-perm-prompt-007
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            # A scheduling delay leaves 125 ms of the configured five seconds.
            # The real receive must time out even though the HUD card is live.
            payload = slice1_payload("Bash", {"command": "git status"})
            with observed_fallback(payload, adapter.env, answer_at=4.875) as events:
                # The card may have cleared before this process runs again.
                publish = wait_call(lambda e: e["body"].get("params", {}).get("name") == "hud_publish")
                sibling, card = publish["session"], publish["body"]["params"]["arguments"]
            assert events == [["connect", 0, True], ["recv", 1, True],
                              ["recv", 0.125, False], {"end": "expired"}]
            clear = wait_call(lambda e: e["body"].get("params", {}).get("name") == "hud_clear")
            assert clear["session"] == sibling
            assert clear["body"]["params"]["arguments"] == {
                "surface": "zone:notification-area", "key": "permission",
            }
            with FakeHud.condition:
                assert FakeHud.condition.wait_for(
                    lambda: "permission" not in FakeHud.card_slots.get(sibling, {}), 3
                )
            # A late click on the cleared card cannot approve a subsequent request.
            deliver_card_action(sibling, "permission", "late-allow", card["content"]["actions"][0]["callback_id"])
            follow_up = spawn_hook(slice1_payload("Bash", {"command": "echo next"}), env=adapter.env)
            try:
                _, next_card = wait_card("permission")
                wait_call(lambda e: "late-allow" in e["body"].get("params", {}).get("arguments", {}).get("ack", []))
                assert follow_up.poll() is None
                deliver_card_action(sibling, "permission", "next-deny", next_card["content"]["actions"][1]["callback_id"])
                out2, err2 = follow_up.communicate(timeout=3)
            finally:
                if follow_up.poll() is None:
                    follow_up.kill()
                    follow_up.wait(timeout=2)
            assert (follow_up.returncode, err2) == (0, b"")
            assert json.loads(out2)["hookSpecificOutput"]["decision"] == {
                "behavior": "deny", "message": "Denied from HUD",
            }


@pytest.mark.parametrize("mode", ["pre-publish-timeout", "in-flight-disconnect", "in-flight-refused-keeps-incumbent"])
def test_e2e_permission_admission_timeout_and_in_flight_disconnect(hud, mode):
    # REQ-perm-prompt-003, REQ-perm-prompt-007
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-perm-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            if mode == "pre-publish-timeout":
                FakeHud.modes["tze-hud-card"] = "hold"
                proc = spawn_hook(slice1_payload("Bash", {"command": "git status"}), env=adapter.env)
                try:
                    wait_call(lambda e: e["body"].get("id") == "tze-hud-card")
                    out, err = proc.communicate(timeout=3)
                    assert (proc.returncode, out, err) == (0, b"", b"")
                    assert not card_calls("hud_publish")
                    assert not card_calls("hud_clear")
                    assert not FakeHud.card_slots
                finally:
                    FakeHud.release.set()
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=2)
                return
            if mode == "in-flight-disconnect":
                reached, release = threading.Event(), threading.Event()
                FakeHud.card_publish_gate = (reached, release)
                proc = spawn_hook(slice1_payload("Bash", {"command": "git status"}), env=adapter.env)
                try:
                    sibling, _ = wait_card("permission")
                    assert reached.wait(timeout=3)
                    proc.send_signal(signal.SIGTERM)
                    out, err = proc.communicate(timeout=3)
                    assert (proc.returncode, out, err) == (0, b"", b"")
                finally:
                    release.set()
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=2)
                clear = wait_call(lambda e: e["body"].get("params", {}).get("name") == "hud_clear")
                assert clear["session"] == sibling
                assert clear["body"]["params"]["arguments"] == {
                    "surface": "zone:notification-area", "key": "permission",
                }
                with FakeHud.condition:
                    assert FakeHud.condition.wait_for(
                        lambda: "permission" not in FakeHud.card_slots.get(sibling, {}), 3
                    )
                return
            incumbent = spawn_hook(slice1_payload("Bash", {"command": "echo first"}), env=adapter.env)
            try:
                sibling, first_card = wait_card("permission")
                first_allow = first_card["content"]["actions"][0]["callback_id"]
                reached, release = threading.Event(), threading.Event()
                FakeHud.card_publish_gate = (reached, release)
                FakeHud.card_refusal = True
                second = spawn_hook(slice1_payload("Bash", {"command": "echo second"}), env=adapter.env)
                try:
                    assert reached.wait(timeout=3)
                    second.send_signal(signal.SIGTERM)
                    out2, err2 = second.communicate(timeout=3)
                    assert (second.returncode, out2, err2) == (0, b"", b"")
                finally:
                    release.set()
                    if second.poll() is None:
                        second.kill()
                        second.wait(timeout=2)
                deliver_card_action(sibling, "permission", "incumbent-allow", first_allow)
                out1, err1 = incumbent.communicate(timeout=3)
                assert (incumbent.returncode, err1) == (0, b"")
                assert json.loads(out1)["hookSpecificOutput"]["decision"] == {"behavior": "allow"}
                assert not card_calls("hud_clear")
            finally:
                if incumbent.poll() is None:
                    incumbent.kill()
                    incumbent.wait(timeout=2)
