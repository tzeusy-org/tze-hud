#!/usr/bin/env python3
"""Opt-in Claude idle_prompt handler. A HUD press selects a local instruction."""

import json
import os
from pathlib import Path
import signal
import stat
import sys
import unicodedata

import portal_hook

CONFIG_LIMIT = 8192
HOOK_TIMEOUT_MS = 630_000
DEFAULT_NUDGES = (
    ("Keep going", "Continue with the next step of your plan."),
    ("Verify", "Run the project's checks and fix what fails."),
    ("Wrap up", "Summarize what changed and what is left, then stop."),
    ("Open a PR", "Commit your work on a new branch, open a pull request, then run `hud_pr.py hold <number>`. Do not merge."),
)


class InvalidConfig(Exception):
    """The opt-in instruction file cannot be used safely."""


def read_config(path):
    """Open the selected instruction file once, checking that exact descriptor."""
    flags = os.O_RDONLY | os.O_NOFOLLOW
    try:
        directory = os.open(path.parent, flags | os.O_DIRECTORY)
    except FileNotFoundError:
        return None
    try:
        parent = os.fstat(directory)
        if parent.st_uid != os.getuid() or parent.st_mode & 0o022:
            raise InvalidConfig
        try:
            fd = os.open(path.name, flags | os.O_NONBLOCK, dir_fd=directory)
        except FileNotFoundError:
            return None
        with os.fdopen(fd, "rb") as file:
            info = os.fstat(file.fileno())
            if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                    or stat.S_IMODE(info.st_mode) != 0o600 or info.st_size > CONFIG_LIMIT):
                raise InvalidConfig
            data = file.read(CONFIG_LIMIT + 1)
            if len(data) > CONFIG_LIMIT:
                raise InvalidConfig
            return data
    finally:
        os.close(directory)


def load_nudges(path):
    try:
        data = read_config(path)
        if data is None:
            return DEFAULT_NUDGES
        try:
            import tomllib
        except ModuleNotFoundError:
            import tomli as tomllib
        content = tomllib.loads(data.decode("utf-8"))
        rows = content.get("nudges")
        if content.keys() != {"nudges"} or not isinstance(rows, list) or not 1 <= len(rows) <= 4:
            raise InvalidConfig
        choices = []
        for row in rows:
            if not isinstance(row, dict) or row.keys() != {"label", "instruction"}:
                raise InvalidConfig
            label, instruction = row["label"], row["instruction"]
            if (not isinstance(label, str) or label != label.strip() or not 1 <= len(label) <= 16
                    or portal_hook.final_text(label) != label or label.splitlines() != [label]
                    or "\t" in label
                    or not isinstance(instruction, str) or not instruction.strip()):
                raise InvalidConfig
            choices.append((label, instruction))
        if len({unicodedata.normalize("NFC", label) for label, _ in choices}) != len(choices):
            raise InvalidConfig
        return choices
    except (OSError, ValueError, ImportError, RecursionError):
        raise InvalidConfig from None


def interrupt(*_):
    raise KeyboardInterrupt


def main():
    if sys.platform != "linux" or sys.argv[1:]:
        return 0
    try:
        raw = sys.stdin.buffer.read(portal_hook.INPUT_LIMIT + 1)
        if len(raw) > portal_hook.INPUT_LIMIT:
            return 0
        payload = json.loads(raw.decode("utf-8"), object_pairs_hook=portal_hook.unique_object)
        if not isinstance(payload, dict) or "agent_id" in payload:
            return 0
        transport = portal_hook.hook_transport()
        event = portal_hook.normalize_event(payload, transport)
        if (event is None or event["event"] != "Notification" or event.get("notice") != "idle_prompt"
                or "prompt" not in event):
            return 0
        nudges = load_nudges(Path.home() / ".config" / "tze-hud" / "nudges.toml")
        result = portal_hook.request_card(
            "nudge", "Session is idle", "", [label for label, _ in nudges],
            timeout_ms=HOOK_TIMEOUT_MS, ttl_ms=transport.CARD_TTL_MS,
            idle={"session": event["session"], "prompt": event["prompt"]},
        )
        if result["end"] == "answer":
            print(nudges[result["index"]][1], file=sys.stderr, flush=True)
            return 2
    except InvalidConfig:
        print("hud_nudge: invalid or unsafe nudges.toml", file=sys.stderr, flush=True)
    except (ImportError, OSError, ValueError, TypeError, RecursionError, KeyboardInterrupt):
        pass
    return 0


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupt)
    raise SystemExit(main())
