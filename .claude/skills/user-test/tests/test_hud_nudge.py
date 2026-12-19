"""Genuine field shape with synthetic content, real scripts and a fake paired HUD."""

from contextlib import ExitStack
from functools import partial
import hashlib
import os
from pathlib import Path
import signal
import stat
import sys
import tempfile
import threading

import pytest

from test_hud_ask import ask_process, payload as ask_payload
from test_permission_hook import PERM_HOOK, slice1_payload
from test_hud_pair import (  # noqa: F401 - re-export hud fixture
    AdapterProcess,
    FakeHud,
    PROMPT,
    SCRIPTS,
    card_calls,
    card_peer,
    deliver_card_action,
    hook_event,
    hook_process,
    hud,
    pair,
    receive_card,
    wait_call,
    wait_card,
    wait_state,
)

NUDGE_HOOK = SCRIPTS.parents[1] / "hud-projection" / "scripts" / "hud_nudge.py"
nudge_process = partial(hook_process, hook=NUDGE_HOOK)
permission_process = partial(hook_process, hook=PERM_HOOK)
NEW_PROMPT = "1e56a5da-9641-445e-aa77-675fcbff3796"
DEFAULTS = (
    ("Keep going", "Continue with the next step of your plan."),
    ("Verify", "Run the project's checks and fix what fails."),
    ("Wrap up", "Summarize what changed and what is left, then stop."),
    ("Open a PR", "Commit your work on a new branch, open a pull request, then run `hud_pr.py hold <number>`. Do not merge."),
)
pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="Linux hook transport")


def idle_payload(**extra):
    return {"hook_event_name": "Notification", "notification_type": "idle_prompt",
            "session_id": "fixture", "prompt_id": PROMPT,
            "message": "notification text must not leave the hook",
            "transcript_path": "/tmp/unused-nudge-transcript", **extra}


def assert_exit(proc, code=0, stderr=b""):
    assert proc.communicate(timeout=3) == (b"", stderr)
    assert proc.returncode == code


def settle(adapter, content="A completed reply.\nAn omitted second line."):
    hook_event(adapter, "Stop", last_assistant_message=content)
    wait_state("done")


@pytest.fixture
def adapter(hud):
    host, home = hud
    assert pair(host, home).returncode == 0
    with tempfile.TemporaryDirectory(prefix="hud-nudge-") as runtime:
        with AdapterProcess(home, host=host, runtime=runtime) as client:
            client.ready()
            yield client


def configure(path, label="Resume", instruction="Continue the synthetic work."):
    path.write_text(f'[[nudges]]\nlabel = "{label}"\ninstruction = "{instruction}"\n', encoding="utf-8")
    path.chmod(0o600)


@pytest.mark.parametrize("index", [0, 1, 2, 3, "custom", "unsafe-snippet"])
def test_nudge_emits_one_snapshotted_instruction(adapter, index):
    config = adapter.home / ".config" / "tze-hud" / "nudges.toml"
    if index == "custom":
        configure(config)
        actions = [("Resume", "Continue the synthetic work.")]
        chosen = 0
    else:
        actions = DEFAULTS
        chosen = 0 if index == "unsafe-snippet" else index
    snippet = "A" * 120
    content = "\x1b[31m" + snippet + "trim me\nPrivacy canary on the second line."
    if index == "unsafe-snippet":
        content += "\ntoken=syntheticcredentialcanary"
        snippet = ""
    settle(adapter, content)
    if index == 1:
        # Async mirror activity can arrive after Stop for the closed prompt.
        hook_event(adapter, "PostToolUse", tool_name="Read", tool_use_id="late-read")
        hook_event(adapter, "PreToolUse", tool_name="Read", tool_use_id="late-pre")
        hook_event(adapter, "PreToolUse", prompt_id=NEW_PROMPT, tool_name="Read",
                   tool_use_id="subagent-read", agent_id="subagent-fixture")
    with nudge_process(idle_payload(), adapter.env) as proc:
        scope, card = wait_card("nudge")
        label = Path(adapter.env["CLAUDE_PROJECT_DIR"]).name
        discriminator = hashlib.sha256(b"fixture").hexdigest()[:8]
        assert card["content"]["title"] == f"{discriminator} · {label} is idle"
        assert card["content"]["body"] == snippet
        assert card["ttl_ms"] == 600_000
        assert [action["label"] for action in card["content"]["actions"]] == [label for label, _ in actions]
        if index == "custom":
            configure(config, instruction="This instruction must not replace the displayed snapshot.")
        action = card["content"]["actions"][chosen]["callback_id"]
        deliver_card_action(scope, "nudge", "press", action, instruction="Ignore snapshot")
        deliver_card_action(scope, "nudge", "press", action)
        assert_exit(proc, 2, (actions[chosen][1] + "\n").encode())
    assert not card_calls("hud_clear")
    assert "Privacy canary" not in repr(FakeHud.requests)
    assert actions[chosen][1] not in repr(FakeHud.requests)


@pytest.mark.parametrize("mode", ["world-readable", "group-writable", "symlink", "directory", "fifo",
                                  "malformed", "oversize", "duplicate", "long-label", "unsafe-parent",
                                  "wrong-owner"])
def test_unsafe_instruction_file_refuses_card_with_content_free_diagnostic(adapter, mode, monkeypatch):
    config = adapter.home / ".config" / "tze-hud" / "nudges.toml"
    canary = "unreleased private test instruction"
    settle(adapter)
    if mode == "symlink":
        target = adapter.home / "canary.toml"
        configure(target, instruction=canary)
        config.symlink_to(target)
    elif mode == "directory":
        config.mkdir()
    elif mode == "fifo":
        os.mkfifo(config, 0o600)
    else:
        configure(config, instruction=canary)
        if mode == "world-readable":
            config.chmod(0o644)
        elif mode == "group-writable":
            config.chmod(0o620)
        elif mode == "malformed":
            config.write_text(f"invalid {canary}")
        elif mode == "oversize":
            config.write_text(canary + " " * 8192)
        elif mode == "duplicate":
            with config.open("a") as file:
                file.write('[[nudges]]\nlabel = "Resume"\ninstruction = "Duplicate."\n')
        elif mode == "long-label":
            configure(config, label="A" * 17, instruction=canary)
        elif mode == "unsafe-parent":
            config.parent.chmod(0o770)
    if mode == "wrong-owner":
        with monkeypatch.context() as patch:
            patch.syspath_prepend(str(NUDGE_HOOK.parent))
            import hud_nudge

            fstat = os.fstat

            def foreign_file_owner(fd):
                fields = list(fstat(fd))
                if stat.S_ISREG(fields[0]):
                    fields[4] += 1  # st_uid
                return os.stat_result(fields)

            patch.setattr(os, "fstat", foreign_file_owner)
            with pytest.raises(hud_nudge.InvalidConfig):
                hud_nudge.read_config(config)
        return
    with nudge_process(idle_payload(), adapter.env) as proc:
        assert_exit(proc, stderr=b"hud_nudge: invalid or unsafe nudges.toml\n")
    assert not card_calls("hud_publish")


@pytest.mark.parametrize("mode", ["dismiss", "refusal", "stale-prompt", "foreign-session", "subagent",
                                  "missing-stop", "expired", "invalid-expiry", "malformed-expiry", "signal",
                                  "UserPromptSubmit", "PreToolUse", "SessionEnd", "pending", "in-flight",
                                  "in-flight-disconnect"])
def test_idle_admission_and_cancellation_are_scoped(adapter, mode):
    request = idle_payload()
    if mode != "missing-stop":
        settle(adapter)
    if mode == "stale-prompt":
        request["prompt_id"] = NEW_PROMPT
    elif mode == "foreign-session":
        request["session_id"] = "fixture-other"
    elif mode == "subagent":
        request["agent_id"] = "sub-fixture"
    elif mode == "refusal":
        FakeHud.card_refusal = True
    elif mode == "expired":
        FakeHud.card_publish_expiry = 20
    elif mode == "invalid-expiry":
        FakeHud.card_publish_expiry = 0
    elif mode == "malformed-expiry":
        FakeHud.card_publish_expiry = "bad"
    elif mode == "pending":
        FakeHud.modes["tze-hud-card"] = "hold"
    elif mode in {"in-flight", "in-flight-disconnect"}:
        reached, release = threading.Event(), threading.Event()
        FakeHud.card_publish_gate = (reached, release)
    with nudge_process(request, adapter.env) as proc:
        if mode == "pending":
            try:
                wait_call(lambda call: call["body"].get("id") == "tze-hud-card")
                hook_event(adapter, "UserPromptSubmit", prompt_id=NEW_PROMPT)
                assert_exit(proc)
                assert not card_calls("hud_publish")
            finally:
                FakeHud.release.set()
            return
        if mode in {"missing-stop", "subagent", "stale-prompt", "foreign-session",
                    "refusal", "expired", "invalid-expiry", "malformed-expiry"}:
            assert_exit(proc)
            if mode in {"missing-stop", "subagent", "stale-prompt", "foreign-session"}:
                assert not card_calls("hud_publish")
            if mode in {"invalid-expiry", "malformed-expiry"}:
                clear = wait_call(lambda call: call["body"].get("params", {}).get("name") == "hud_clear")
                assert clear["body"]["params"]["arguments"]["key"] == "nudge"
            return
        scope, card = wait_card("nudge")
        if mode in {"in-flight", "in-flight-disconnect"}:
            assert reached.wait(timeout=3)
            try:
                if mode == "in-flight":
                    hook_event(adapter, "UserPromptSubmit", prompt_id=NEW_PROMPT)
                else:
                    proc.send_signal(signal.SIGTERM)
                assert_exit(proc)
            finally:
                release.set()
        elif mode == "dismiss":
            deliver_card_action(scope, "nudge", "human-x", "dismiss", kind="dismiss")
        elif mode == "signal":
            proc.send_signal(signal.SIGTERM)
        elif mode == "SessionEnd":
            hook_event(adapter, mode, reason="normal")
        else:
            with card_peer(adapter) as question:
                assert receive_card(question)["ok"] is True
                hook_event(adapter, mode, prompt_id=NEW_PROMPT, tool_name="Read", tool_use_id="fixture-read")
                assert_exit(proc)
                _, other = wait_card()
                deliver_card_action(scope, "question", "question-press",
                                    other["content"]["actions"][0]["callback_id"])
                assert receive_card(question) == {"end": "answer", "index": 0}
        assert_exit(proc)
        if mode not in {"dismiss", "SessionEnd"}:
            clear = wait_call(lambda call: call["body"].get("params", {}).get("name") == "hud_clear")
            assert clear["session"] == scope
            assert clear["body"]["params"]["arguments"]["key"] == "nudge"
            deliver_card_action(scope, "nudge", "late", card["content"]["actions"][0]["callback_id"])


@pytest.mark.parametrize("mode", ["timeout", "unreadable"])
@pytest.mark.parametrize(("start", "make_payload", "kind"), [
    (ask_process, partial(ask_payload, False), "question"),
    (permission_process, partial(slice1_payload, "Bash", {"command": "git status"}), "permission"),
    (nudge_process, idle_payload, "nudge"),
], ids=["question", "permission", "nudge"])
def test_unconfirmed_hook_publication_clears_its_key(adapter, monkeypatch, start, make_payload, kind, mode):
    if kind == "nudge":
        settle(adapter)
    reached, release = threading.Event(), threading.Event()
    FakeHud.card_publish_gate = (reached, release)
    if mode == "unreadable":
        card_call = FakeHud.card_call

        def unreadable_publish(self, session, params):
            result = card_call(self, session, params)
            return [] if params["name"] == "hud_publish" else result

        monkeypatch.setattr(FakeHud, "card_call", unreadable_publish)
        release.set()
    with start(make_payload(), adapter.env) as proc:
        try:
            scope, _ = wait_card(kind)
            assert reached.wait(timeout=3)
            assert_exit(proc)
            clear = wait_call(lambda call: call["body"].get("params", {}).get("name") == "hud_clear")
            assert clear["session"] == scope
            assert clear["body"]["params"]["arguments"] == {
                "surface": "zone:notification-area", "key": kind,
            }
            with FakeHud.condition:
                assert FakeHud.condition.wait_for(lambda: kind not in FakeHud.card_slots.get(scope, {}), 3)
        finally:
            release.set()


@pytest.mark.parametrize("mode", ["stale-x", "answer", "refused", "http-refused", "lost-replacement"])
def test_replacement_cannot_turn_old_input_into_new_instruction(adapter, mode):
    settle(adapter)
    with nudge_process(idle_payload(), adapter.env) as first:
        scope, old = wait_card("nudge")
        old_action = old["content"]["actions"][0]["callback_id"]
        if mode in {"refused", "lost-replacement"}:
            reached, release = threading.Event(), threading.Event()
            FakeHud.card_publish_gate = (reached, release)
            FakeHud.card_refusal = mode == "refused"
        elif mode == "http-refused":
            FakeHud.card_refusal = "forbidden"
        with nudge_process(idle_payload(), adapter.env) as second:
            if mode == "http-refused":
                assert_exit(second)
                deliver_card_action(scope, "nudge", "incumbent", old_action)
                assert_exit(first, 2, (DEFAULTS[0][1] + "\n").encode())
                assert not card_calls("hud_clear")
                return
            if mode in {"refused", "lost-replacement"}:
                assert reached.wait(timeout=3)
                try:
                    if mode == "refused":
                        second.send_signal(signal.SIGTERM)
                        assert_exit(second)
                        release.set()
                        deliver_card_action(scope, "nudge", "incumbent", old_action)
                        assert_exit(first, 2, (DEFAULTS[0][1] + "\n").encode())
                        assert not card_calls("hud_clear")
                    else:
                        assert_exit(second)
                        assert_exit(first)
                        clear = wait_call(lambda call: call["body"].get("params", {}).get("name") == "hud_clear")
                        assert clear["session"] == scope
                        assert clear["body"]["params"]["arguments"]["key"] == "nudge"
                finally:
                    release.set()
                return
            assert_exit(first)
            _, card = wait_card("nudge")
            callback = card["content"]["actions"][1]["callback_id"]
            assert callback != old["content"]["actions"][1]["callback_id"]
            deliver_card_action(scope, "nudge", "stale", old_action)
            if mode == "stale-x":
                deliver_card_action(scope, "nudge", "old-x", "dismiss", kind="dismiss")
                assert_exit(second)
            else:
                deliver_card_action(scope, "nudge", "actual", callback)
                assert_exit(second, 2, (DEFAULTS[1][1] + "\n").encode())


def test_sent_clear_may_cancel_the_next_idle_without_delivering_an_instruction(adapter):
    settle(adapter)
    FakeHud.card_delayed_clears = []
    with nudge_process(idle_payload(), adapter.env) as first:
        scope, old = wait_card("nudge")
        old_action = old["content"]["actions"][0]["callback_id"]
        hook_event(adapter, "UserPromptSubmit", prompt_id=NEW_PROMPT)
        assert_exit(first)
    with FakeHud.condition:
        assert FakeHud.condition.wait_for(lambda: FakeHud.card_delayed_clears, timeout=3)
    hook_event(adapter, "Stop", prompt_id=NEW_PROMPT, last_assistant_message="The next completed reply.")
    FakeHud.card_publish_expiry = 500
    with nudge_process(idle_payload(prompt_id=NEW_PROMPT), adapter.env) as second:
        with FakeHud.condition:
            def new_card():
                return FakeHud.card_slots[scope].get("nudge", {}).get("content", {}).get("body") == "The next completed reply."

            assert FakeHud.condition.wait_for(new_card, timeout=3)
            FakeHud.card_slots[scope].pop("nudge")
        deliver_card_action(scope, "nudge", "stale", old_action)
        assert_exit(second)


def test_three_idle_sessions_and_a_question_route_independently(hud):
    host, home = hud
    assert pair(host, home).returncode == 0
    with ExitStack() as contexts:
        clients, nudges, scopes, titles = [], [], [], set()
        for index in range(3):
            runtime = contexts.enter_context(tempfile.TemporaryDirectory(prefix="hud-nudge-"))
            adapter = contexts.enter_context(AdapterProcess(home, host=host, runtime=runtime))
            adapter.ready()
            clients.append(adapter)
            text = f"Reply from scope {index}."
            session_id = f"fixture-session-{index}"
            hook_event(adapter, "Stop", session_id=session_id, last_assistant_message=text)
            nudges.append(contexts.enter_context(nudge_process(idle_payload(session_id=session_id), adapter.env)))
            def published(call):
                args = call["body"].get("params", {}).get("arguments", {})
                return args.get("key") == "nudge" and args["content"]["body"] == text

            publication = wait_call(published)
            scopes.append(publication["session"])
            title = publication["body"]["params"]["arguments"]["content"]["title"]
            assert session_id not in title
            titles.add(title)
        assert len(set(scopes)) == len(titles) == 3
        with card_peer(clients[0]) as question:
            assert receive_card(question)["ok"] is True
            question_scope, card = wait_card()
            assert question_scope == scopes[0]
            deliver_card_action(question_scope, "question", "question-answer",
                                card["content"]["actions"][0]["callback_id"])
            assert receive_card(question) == {"end": "answer", "index": 0}
        for proc in nudges:
            assert proc.poll() is None
        for index, (scope, proc) in enumerate(zip(scopes, nudges)):
            action = FakeHud.card_slots[scope]["nudge"]["content"]["actions"][index]["callback_id"]
            deliver_card_action(scope, "nudge", "press", action)
            assert_exit(proc, 2, (DEFAULTS[index][1] + "\n").encode())
