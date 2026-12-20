"""AskUserQuestion subprocess tests using synthetic inputs from the Claude hook docs."""

from contextlib import suppress
from functools import partial
import json
import os
from pathlib import Path
import signal
import sys
import tempfile

import pytest

from card_hook_fixture import observed_card_hook
from test_hud_pair import (  # noqa: F401 - re-export hud fixture
    AdapterProcess,
    FakeHud,
    SCRIPTS,
    card_calls,
    deliver_card_action,
    hook_process,
    hook_listener,
    hud,
    pair_for_adapter,
    wait_call,
    wait_card,
)

ASK_HOOK = Path(__file__).resolve().parents[2] / "hud-projection" / "scripts" / "hud_ask.py"
pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="Linux hook transport")


def payload(second=True):
    questions = [{
        "question": "Which framework?",
        "header": "Framework",
        "options": [
            {"label": "React", "description": "Component library", "preview": "<Example />"},
            {"label": "Vue", "description": "Progressive framework"},
        ],
    }]
    if second:
        questions.append({
            "question": "Which output?",
            "header": "Output",
            "multiSelect": False,
            "options": [{"label": label} for label in ("HTML", "JSON", "Markdown", "Text")],
        })
    return {
        "hook_event_name": "PreToolUse",
        "tool_name": "AskUserQuestion",
        "transcript_path": "/tmp/unused-fixture-transcript",
        "tool_input": {"questions": questions, "metadata": {"source": "fixture"}},
    }


ask_process = partial(hook_process, hook=ASK_HOOK)


def assert_fallback(proc, *, timeout=3):
    assert proc.communicate(timeout=timeout) == (b"", b"")
    assert proc.returncode == 0


@pytest.fixture
def ask_adapter(hud):
    host, home = hud
    pair_for_adapter(host, home)
    with tempfile.TemporaryDirectory(prefix="hud-ask-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as adapter:
            adapter.ready()
            yield adapter


@pytest.mark.parametrize("mode", ["multiselect", "extra-option", "duplicate-question", "duplicate-label",
                                  "unsafe-label", "multiline", "description", "preview", "packet-size", "stdin-size", "syntax", "wrong-event",
                                  "wrong-tool", "nonfinite"])
def test_whole_call_preflight(hook_listener, mode):
    request = payload()
    first, second = request["tool_input"]["questions"]
    if mode == "multiselect":
        second["multiSelect"] = True
    elif mode == "extra-option":
        second["options"].append({"label": "Other"})
    elif mode == "duplicate-question":
        second["question"] = first["question"]
    elif mode == "duplicate-label":
        second["options"][1]["label"] = " HTML "
    elif mode == "unsafe-label":
        second["options"][0]["label"] = "Yes\u202e"
    elif mode == "multiline":
        second["question"] = "Which\noutput?"
    elif mode in {"description", "preview"}:
        second["options"][0][mode] = {"invalid": True}
    elif mode == "packet-size":
        second["question"] = "a" * (16 * 1024)
    elif mode == "stdin-size":
        request = b" " * (64 * 1024 + 1)
    elif mode == "syntax":
        request = b"{not json"
    elif mode == "wrong-event":
        request["hook_event_name"] = "PermissionRequest"
    elif mode == "wrong-tool":
        request["tool_name"] = "ExitPlanMode"
    elif mode == "nonfinite":
        request["tool_input"]["metadata"] = {"value": float("inf")}
    with ask_process(request, os.environ) as proc:
        assert_fallback(proc)
    # Invalid questions must stop before even connecting to the adapter.
    with pytest.raises(BlockingIOError):
        hook_listener.socket.accept()


@pytest.mark.parametrize("mode", ["single", "multiple", "partial", "signal", "refused", "clipped"])
def test_ask_consumes_scoped_actions_or_falls_back(ask_adapter, mode):
    request = payload(second=mode in {"multiple", "partial"})
    if mode == "refused":
        FakeHud.card_refusal = True
    if mode == "clipped":
        FakeHud.card_clipped = {"actions": 3}
    with ask_process(request, ask_adapter.env) as proc:
        if mode in {"refused", "clipped"}:
            assert_fallback(proc)
            return
        sibling, card = wait_card()
        assert sibling != FakeHud.parents[sibling]
        assert card["content"]["title"] == "Framework"
        assert card["content"]["body"] == "Which framework? Press x to answer in the terminal."
        assert [action["label"] for action in card["content"]["actions"]] == ["React", "Vue"]
        assert "ttl_ms" not in card_calls("hud_publish")[-1]["body"]["params"]["arguments"]
        if mode == "signal":
            proc.send_signal(signal.SIGTERM)
            assert_fallback(proc)
            clear = wait_call(lambda call: call["body"].get("params", {}).get("name") == "hud_clear")
            assert clear["session"] == sibling
            assert clear["body"]["params"]["arguments"]["key"] == "question"
            return
        first = card["content"]["actions"][1]["callback_id"]
        deliver_card_action(sibling, "question", "first", first)
        expected = {"Which framework?": "Vue"}
        if mode in {"multiple", "partial"}:
            with FakeHud.condition:
                def current_card():
                    return FakeHud.card_slots[sibling].get("question", {})

                assert FakeHud.condition.wait_for(
                    lambda: current_card().get("content", {}).get("title") == "Output", timeout=3,
                )
                card = current_card()
            assert [action["label"] for action in card["content"]["actions"]] == [
                "HTML", "JSON", "Markdown", "Text",
            ]
            deliver_card_action(sibling, "question", "old-callback", first)
            if mode == "partial":
                deliver_card_action(sibling, "question", "old-x", "dismiss", kind="dismiss")
                assert_fallback(proc)
                return
            second = card["content"]["actions"][3]["callback_id"]
            deliver_card_action(sibling, "question", "second", second)
            expected["Which output?"] = "Text"
        out, err = proc.communicate(timeout=3)
    assert (proc.returncode, err) == (0, b"")
    assert json.loads(out) == {"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow",
        "updatedInput": {**request["tool_input"], "answers": expected},
    }}
    assert not card_calls("hud_clear")


@pytest.mark.parametrize("answer_at", [5.000, 5.001], ids=["press-grace", "press-grace-end"])
def test_ask_press_grace_after_admission(hook_listener, answer_at):
    # 1 ms of answer time plus exactly 5 s of grace for an in-progress press.
    # Both answers arrive after the separate 1 s admission deadline.
    with observed_card_hook(ASK_HOOK, payload(False), os.environ, answer_at=answer_at) as (proc, wait):
        hook_listener.socket.settimeout(3)
        with hook_listener.socket.accept()[0] as peer:
            peer.settimeout(3)
            assert json.loads(peer.recv(16 * 1024))["kind"] == "question"
            peer.sendall(b'{"ok":true,"expires_in_ms":1}')
            assert wait() == pytest.approx(5.001)
            peer.sendall(b'{"end":"answer","index":0}')
            if answer_at == 5.001:
                assert_fallback(proc)
            else:
                out, err = proc.communicate(timeout=3)
                assert (proc.returncode, err) == (0, b"")
                assert json.loads(out)["hookSpecificOutput"]["updatedInput"]["answers"] == {
                    "Which framework?": "React",
                }
            assert peer.recv(1) == b""
        hook_listener.socket.setblocking(False)
        with pytest.raises(BlockingIOError):
            hook_listener.socket.accept()


@pytest.mark.parametrize("mode", ["no-socket", "admission-timeout", "zero", "negative", "bool", "large",
                                  "disconnect", "malformed-answer", "superseded", "expiry",
                                  "duplicate-admission", "contradictory-admission", "duplicate-answer",
                                  "contradictory-answer", "truncated-answer", "explicit-ttl"])
def test_ask_obeys_adapter_expiry_and_validates_terminal_packets(monkeypatch, mode):
    monkeypatch.syspath_prepend(str(SCRIPTS))
    from hud_hook_socket import HookListener

    with tempfile.TemporaryDirectory(prefix="hud-ask-") as runtime:
        monkeypatch.setenv("XDG_RUNTIME_DIR", runtime)
        if mode == "no-socket":
            with ask_process(payload(False), os.environ) as proc:
                assert_fallback(proc)
            return
        listener = HookListener.open(os.getpid())
        assert listener is not None
        try:
            listener.socket.settimeout(3)
            request = payload(False)
            command = None
            if mode == "explicit-ttl":
                # Exercise the reusable client with a valid explicit lifetime
                # beyond the configured default answer-window bound.
                command = [sys.executable, "-c", (
                    "import json, portal_hook; "
                    "print(json.dumps(portal_hook.request_card('question', 'Format', 'Which output?', "
                    "['JSON'], timeout_ms=1000, ttl_ms=500_000)))"
                )]
                monkeypatch.setenv("PYTHONPATH", str(ASK_HOOK.parent))
            with ask_process(request, os.environ, command=command) as proc:
                with listener.socket.accept()[0] as peer:
                    peer.settimeout(3)
                    assert json.loads(peer.recv(16 * 1024))["kind"] == "question"
                    if mode == "admission-timeout":
                        assert_fallback(proc, timeout=1.5)
                        assert peer.recv(1) == b""
                        return
                    expires = {"zero": 0, "negative": -1, "bool": True, "large": 300_001,
                               "explicit-ttl": 500_000}.get(mode, 1)
                    admission = {
                        "duplicate-admission": b'{"ok":false,"ok":true,"expires_in_ms":1}',
                        "contradictory-admission": b'{"end":"error","ok":true,"expires_in_ms":1}',
                    }.get(mode, json.dumps({"ok": True, "expires_in_ms": expires}).encode())
                    peer.sendall(admission)
                    answer = b'{"end":"answer","index":0}'
                    if mode in {"zero", "negative", "bool", "large", "duplicate-admission",
                                "contradictory-admission"}:
                        # An invalid admission must never open an answer wait.
                        with suppress(BrokenPipeError):
                            peer.sendall(answer)
                    terminal = {
                        "malformed-answer": b'{"end":"answer","index":true}',
                        "superseded": b'{"end":"superseded"}',
                        "duplicate-answer": b'{"end":"dismissed","end":"answer","index":0}',
                        "contradictory-answer": b'{"end":"answer","index":0,"ok":false}',
                        "truncated-answer": answer.ljust(16 * 1024) + b'!',
                        "explicit-ttl": answer,
                    }.get(mode)
                    if terminal is not None:
                        peer.sendall(terminal)
                    if mode == "explicit-ttl":
                        out, err = proc.communicate(timeout=3)
                        assert (proc.returncode, err) == (0, b"")
                        assert json.loads(out) == {"end": "answer", "index": 0}
                        return
                    if mode == "expiry":
                        peer.settimeout(7)
                        assert peer.recv(1) == b""
                        assert_fallback(proc)
                        return
                assert_fallback(proc)
        finally:
            listener.close()


def test_concurrent_ask_helpers_route_only_to_their_adapter(ask_adapter, hud):
    host, home = hud
    second_request = payload(False)
    second_request["tool_input"]["questions"][0]["header"] = "Second session"
    with tempfile.TemporaryDirectory(prefix="hud-ask-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as second_adapter:
            second_adapter.ready()
            with ask_process(payload(False), ask_adapter.env) as first:
                first_scope, first_card = wait_card()
                with ask_process(second_request, second_adapter.env) as second:
                    with FakeHud.condition:
                        assert FakeHud.condition.wait_for(
                            lambda: len(FakeHud.card_slots) == 2, timeout=3,
                        )
                        second_scope, = FakeHud.card_slots.keys() - {first_scope}
                        assert FakeHud.parents[first_scope] != FakeHud.parents[second_scope]
                    deliver_card_action(second_scope, "question", "second-x", "dismiss", kind="dismiss")
                    assert_fallback(second)
                    assert first.poll() is None
                    callback = first_card["content"]["actions"][0]["callback_id"]
                    deliver_card_action(first_scope, "question", "first-press", callback)
                    out, err = first.communicate(timeout=3)
                    assert (first.returncode, err) == (0, b"")
                    assert json.loads(out)["hookSpecificOutput"]["updatedInput"]["answers"] == {
                        "Which framework?": "React",
                    }
