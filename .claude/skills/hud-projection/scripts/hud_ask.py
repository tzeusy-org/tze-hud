#!/usr/bin/env python3
"""Opt-in Claude Code AskUserQuestion hook for the session's HUD cards."""

import json
import math
import signal
import sys
import unicodedata

import portal_hook

TERMINAL_HINT = "Press x to answer in the terminal."
# The configured answer window is at most five minutes, plus five seconds for a press.
MAX_CARD_WAIT_MS = portal_hook.MAX_ANSWER_WINDOW_MS + portal_hook.CARD_PRESS_GRACE_MS


def finite_number(raw):
    value = float(raw)
    if not math.isfinite(value):
        raise ValueError("nonfinite JSON number")
    return value


def display_text(value):
    return (
        isinstance(value, str)
        and bool(value.strip())
        and not portal_hook.CREDENTIAL.search(value)
        and all(unicodedata.category(char)[0] != "C" and char not in "\u2028\u2029"
                for char in value)
    )


def prepare_cards(payload):
    """Validate every question and packet before publishing the first one."""
    if (not isinstance(payload, dict) or payload.get("hook_event_name") != "PreToolUse"
            or payload.get("tool_name") != "AskUserQuestion"):
        return None
    tool_input = payload.get("tool_input")
    questions = tool_input.get("questions") if isinstance(tool_input, dict) else None
    if not isinstance(questions, list) or not 1 <= len(questions) <= 4:
        return None

    transport = portal_hook.hook_transport()
    cards, seen = [], set()
    for question in questions:
        if not isinstance(question, dict) or question.get("multiSelect", False) is not False:
            return None
        text, title, options = question.get("question"), question.get("header"), question.get("options")
        if not display_text(text) or not display_text(title):
            return None
        if text in seen or not isinstance(options, list) or not 1 <= len(options) <= 4:
            return None
        labels = []
        for option in options:
            if not isinstance(option, dict) or not display_text(option.get("label")):
                return None
            if any(not isinstance(option.get(field, ""), str) for field in ("description", "preview")):
                return None
            labels.append(option["label"])
        if len({unicodedata.normalize("NFC", label.strip()) for label in labels}) != len(labels):
            return None
        seen.add(text)
        body = f"{text} {TERMINAL_HINT}"
        portal_hook.card_packet(transport, "question", title, body, labels, reject_clipped=True)
        cards.append((text, title, body, labels))
    return cards


def main():
    if sys.platform != "linux" or sys.argv[1:]:
        return
    try:
        raw = sys.stdin.buffer.read(portal_hook.INPUT_LIMIT + 1)
        if len(raw) > portal_hook.INPUT_LIMIT:
            return
        payload = json.loads(raw.decode("utf-8"), object_pairs_hook=portal_hook.unique_object,
                             parse_constant=finite_number, parse_float=finite_number)
        cards = prepare_cards(payload)
        if cards is None:
            return
        answers = {}
        for text, title, body, labels in cards:
            result = portal_hook.request_card(
                "question", title, body, labels, timeout_ms=MAX_CARD_WAIT_MS, reject_clipped=True,
            )
            if result["end"] != "answer":
                return
            answers[text] = labels[result["index"]]
        print(json.dumps({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": {**payload["tool_input"], "answers": answers},
        }}), flush=True)
    except (ImportError, OSError, ValueError, TypeError, RecursionError, KeyboardInterrupt):
        pass


def interrupt(*_):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupt)
    main()
