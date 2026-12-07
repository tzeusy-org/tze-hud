#!/usr/bin/env python3
"""Opt-in fail-closed Claude Code PermissionRequest hook for HUD consent cards."""

import json
import os
from pathlib import Path
import re
import signal
import sys
import unicodedata

sys.path.insert(0, str(Path(__file__).resolve().parent))
import portal_hook

TITLE_LIMIT, BODY_LIMIT = 64, 160
DEFAULT_MAX_WAIT_S, MIN_MAX_WAIT_S, MAX_MAX_WAIT_S = 105, 5, 330
ENV_MAX_WAIT_S = "TZE_HUD_PERMISSION_MAX_WAIT_S"
ACTIONS = ["Allow", "Deny"]
EDIT_TOOLS = frozenset({"Edit", "MultiEdit", "Write", "NotebookEdit"})
READ_TOOLS = frozenset({"Read", "Glob", "Grep"})
DIRECT_FIELDS = {"WebFetch": "url", "WebSearch": "query"}
EXTRA_CREDENTIAL = re.compile(
    r"https?://[^/\s:@]+:[^/\s@]+@|Authorization\s*[:=]\s*Basic\s+\S+", re.IGNORECASE
)


class _StopSignal(BaseException):
    pass


def _stop(*_):
    raise _StopSignal()


def _reject_constant(_):
    raise ValueError("nonfinite JSON number")


def _nonempty(value):
    return value if isinstance(value, str) and value.strip() else None


def parse_max_wait_s(argv, env):
    if not argv:
        raw = env.get(ENV_MAX_WAIT_S, "")
        if not raw:
            return DEFAULT_MAX_WAIT_S
    elif len(argv) == 2 and argv[0] == "--max-wait-s":
        raw = argv[1]
    elif len(argv) == 1 and argv[0].startswith("--max-wait-s="):
        raw = argv[0].split("=", 1)[1]
    else:
        return None
    if not isinstance(raw, str) or not raw.isascii() or not raw.isdigit():
        return None
    return max(MIN_MAX_WAIT_S, min(MAX_MAX_WAIT_S, int(raw)))


def is_credential(text):
    return bool(portal_hook.CREDENTIAL.search(text) or EXTRA_CREDENTIAL.search(text))


def has_credential(root):
    stack = [root]
    while stack:
        item = stack.pop()
        if isinstance(item, str):
            if is_credential(item):
                return True
        elif isinstance(item, dict):
            for key, val in item.items():
                if isinstance(key, str) and (
                    is_credential(key) or (isinstance(val, (str, int, float))
                    and not isinstance(val, bool) and is_credential(f"{key}={val}"))
                ):
                    return True
                stack.append(val)
        elif isinstance(item, list):
            stack.extend(item)
    return False


def has_unsafe_chars(text):
    return bool(portal_hook.ESCAPES.search(text)) or any(
        ch in "\n\r\t\x00" or unicodedata.category(ch)[0] == "C" or unicodedata.category(ch) in ("Zl", "Zp")
        for ch in text
    )


def display_tool(tool_name):
    parts = tool_name.split("__", 2)
    return f"MCP {parts[1]}/{parts[2]}" if len(parts) == 3 and parts[0] == "mcp" and parts[1] and parts[2] else tool_name


def format_body(tool_name, tool_input):
    if tool_name == "Bash":
        return None if tool_input.get("dangerouslyDisableSandbox") else _nonempty(tool_input.get("command"))
    if tool_name in EDIT_TOOLS:
        key = "notebook_path" if tool_name == "NotebookEdit" and "notebook_path" in tool_input else "file_path"
        return _nonempty(tool_input.get(key))
    if tool_name in READ_TOOLS:
        vals = [tool_input.get(k) for k in ("file_path", "path", "pattern")]
        if any(v is not None and not isinstance(v, str) for v in vals):
            return None
        loc, pat = _nonempty(vals[0]) or _nonempty(vals[1]) or "", _nonempty(vals[2]) or ""
        return f"{pat} in {loc}" if pat and loc else (pat or loc or None)
    if tool_name in DIRECT_FIELDS:
        return _nonempty(tool_input.get(DIRECT_FIELDS[tool_name]))
    if not tool_input:
        return "(no arguments)"
    pairs = []
    for key, val in sorted(tool_input.items()):
        if not _nonempty(key) or (val is not None and not isinstance(val, (str, int, float, bool))):
            return None
        pairs.append(f"{key}={val}")
    return ", ".join(pairs)


def format_card(payload):
    if not isinstance(payload, dict) or payload.get("hook_event_name") != "PermissionRequest":
        return None
    tool_name, tool_input = _nonempty(payload.get("tool_name")), payload.get("tool_input")
    if tool_name is None or not isinstance(tool_input, dict) or has_credential(tool_input):
        return None
    title, body = f"Allow {display_tool(tool_name)}?", format_body(tool_name, tool_input)
    if body is None or is_credential(title) or is_credential(body) or has_unsafe_chars(title) or has_unsafe_chars(body):
        return None
    return (title, body) if len(title) <= TITLE_LIMIT and len(body) <= BODY_LIMIT else None


def encode_decision(result):
    if not isinstance(result, dict) or result.get("end") != "answer":
        return ""
    index = result.get("index")
    if type(index) is not int or index not in (0, 1):
        return ""
    decision = {"behavior": "allow"} if index == 0 else {"behavior": "deny", "message": "Denied from HUD"}
    return json.dumps({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}},
                      separators=(",", ":")) + "\n"


def main(argv=None):
    if sys.platform != "linux":
        return 0
    old_handlers = {}
    try:
        for sig in (signal.SIGTERM, signal.SIGINT):
            old_handlers[sig] = signal.getsignal(sig)
            signal.signal(sig, _stop)
        max_wait_s = parse_max_wait_s(sys.argv[1:] if argv is None else argv, os.environ)
        raw = sys.stdin.buffer.read(portal_hook.INPUT_LIMIT + 1) if max_wait_s is not None else b""
        if max_wait_s is None or len(raw) > portal_hook.INPUT_LIMIT:
            return 0
        card = format_card(json.loads(raw.decode("utf-8"), parse_constant=_reject_constant))
        if card is None:
            return 0
        result = portal_hook.request_card(
            "permission", card[0], card[1], ACTIONS,
            timeout_ms=max_wait_s * 1_000, ttl_ms=None, reject_clipped=True,
        )
        output = encode_decision(result)
        if output:
            sys.stdout.write(output)
            sys.stdout.flush()
    except (_StopSignal, KeyboardInterrupt, Exception):
        pass
    finally:
        for sig, handler in old_handlers.items():
            signal.signal(sig, handler)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
