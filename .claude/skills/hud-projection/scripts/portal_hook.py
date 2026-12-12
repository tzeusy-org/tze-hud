#!/usr/bin/env python3
"""Normalize Claude hook events and send one silent, local packet."""

import hashlib
import json
import os
from pathlib import Path
import re
import sys
import unicodedata

INPUT_LIMIT = 65536
MAX_ANSWER_WINDOW_MS = 300_000
CARD_PRESS_GRACE_MS = 5_000

CREDENTIAL = re.compile(
    r"-----BEGIN [A-Z ]*PRIVATE KEY-----|\b(?:sk-(?:ant-)?|gh[pousr]_)[A-Za-z0-9_-]{16,}"
    r"|\bAKIA[A-Z0-9]{16}\b|\bBearer\s+[A-Za-z0-9._-]{16,}"
    r"|(?:api[_-]?key|psk|password|secret|token)\s*[:=]\s*['\"]?\S{8,}",
    re.IGNORECASE,
)
ESCAPES = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")


def digest(value):
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def final_text(value):
    if not isinstance(value, str) or CREDENTIAL.search(value):
        return None
    text = ESCAPES.sub("", value)
    text = "".join(c for c in text if c in "\n\t" or not unicodedata.category(c).startswith("C"))
    if CREDENTIAL.search(text):
        return None
    raw = text.encode("utf-8")
    if len(raw) > 8192:
        marker = "\n[truncated]"
        text = raw[:8192 - len(marker.encode())].decode("utf-8", errors="ignore") + marker
    return text or None


def normalize_event(payload, transport):
    """Discard transcripts, raw tool inputs, messages and other payload fields."""
    if not isinstance(payload, dict) or not isinstance(payload.get("hook_event_name"), str):
        return None
    kind = payload["hook_event_name"]
    event = {"event": kind, "session": payload.get("session_id")}
    if kind == "SessionStart":
        source = payload.get("source")
        if source not in ("startup", "resume", "clear"):
            return None
        event["clear"] = source == "clear"
    elif kind == "SessionEnd":
        event["clear"] = payload.get("reason") == "clear"
    else:
        prompt = payload.get("prompt_id")
        if isinstance(prompt, str):
            event["prompt"] = prompt.lower()
        agent = payload.get("agent_id")
        if agent:
            if kind == "Stop" or not isinstance(agent, str) or len(agent) > 256:
                return None
            if kind in transport.TOOL_EVENTS or kind == "Notification":
                event["agent"] = digest(agent)
        if kind in transport.TOOL_EVENTS:
            tool = payload.get("tool_name")
            tool_id = payload.get("tool_use_id")
            if (not isinstance(tool, str) or not isinstance(tool_id, str)
                    or not 1 <= len(tool_id.encode("utf-8")) <= 256 or "prompt" not in event):
                return None
            event["key"] = "cc-tool-" + digest(event["prompt"] + "\0" + tool_id)
            event["tool"] = tool if tool in transport.TOOL_LABELS else (
                "MCP tool" if tool.startswith("mcp__") else "Tool"
            )
            if (kind == "PostToolUse" and tool == "TodoWrite" and "agent_id" not in payload
                    and os.environ.get("TZE_HUD_TODO_PROGRESS") == "1"):
                data = payload.get("tool_input")
                todos = data.get("todos") if isinstance(data, dict) else None
                if isinstance(todos, list) and all(
                    isinstance(todo, dict) and todo.get("status") in ("pending", "in_progress", "completed")
                    for todo in todos
                ):
                    event["progress"] = [sum(t["status"] == "completed" for t in todos), len(todos)]
        elif kind == "Stop":
            event["content"] = final_text(payload.get("last_assistant_message"))
        elif kind == "Notification":
            event["notice"] = payload.get("notification_type")
    return event if transport.valid_event(event) else None


def hook_transport():
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "user-test" / "scripts"))
    import hud_hook_socket

    return hud_hook_socket


def unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON key")
    return obj


def receive_card_reply(peer, limit, *, strict):
    import socket

    if not strict:
        return json.loads(peer.recv(limit))
    raw, _, flags, _ = peer.recvmsg(limit)
    if flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC):
        raise ValueError("truncated hook reply")
    return json.loads(raw, object_pairs_hook=unique_object)


def card_packet(transport, kind, title, body, actions, *, ttl_ms=None, reject_clipped=False, idle=None):
    request = {"v": 1, "op": "card", "kind": kind, "title": title,
               "body": body, "actions": actions}
    if ttl_ms is not None:
        request["ttl_ms"] = ttl_ms
    if reject_clipped:
        request["reject_clipped"] = True
    if idle is not None:
        request["idle"] = idle
    if not transport.valid_card(request):
        raise ValueError("invalid hook card")
    return transport.packet_bytes(request)


def request_card(kind, title, body, actions, *, timeout_ms, ttl_ms=None, reject_clipped=False, idle=None):
    """Request a local hook card and return its terminal IPC result."""
    import socket
    import time

    error = {"end": "error"}
    if (sys.platform != "linux" or type(timeout_ms) is not int or timeout_ms <= 0
            or type(reject_clipped) is not bool):
        return error
    try:
        transport = hook_transport()
        packet = card_packet(transport, kind, title, body, actions,
                             ttl_ms=ttl_ms, reject_clipped=reject_clipped, idle=idle)
        question = kind == "question"
        strict = question or idle is not None
        start = time.monotonic()
        deadline = start + timeout_ms / 1_000
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
            if not transport.send_packet(peer, packet):
                return error
            admission_deadline = min(start + 1, deadline)
            remaining = admission_deadline - time.monotonic()
            if remaining <= 0:
                return error
            peer.settimeout(remaining)
            reply = receive_card_reply(peer, transport.MAX_PACKET, strict=strict)
            if time.monotonic() >= admission_deadline:
                return error
            if isinstance(reply, dict) and reply.get("end") == "clipped":
                return {"end": "error"} if strict and reply.keys() != {"end"} else {"end": "clipped"}
            if (not isinstance(reply, dict) or reply.get("ok") is not True
                    or type(reply.get("expires_in_ms")) is not int or reply["expires_in_ms"] < 0):
                return error
            if strict and reply.keys() != {"ok", "expires_in_ms"}:
                return error
            if question and ttl_ms is None:
                expires = reply["expires_in_ms"]
                if not 0 < expires <= MAX_ANSWER_WINDOW_MS:
                    return error
                # The HUD reports the answer window without the in-progress press grace.
                deadline = min(deadline, start + (expires + CARD_PRESS_GRACE_MS) / 1_000)
            if idle is not None:
                expires = reply["expires_in_ms"]
                if not 0 < expires <= ttl_ms:
                    return error
                deadline = min(deadline, start + expires / 1_000)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return {"end": "expired"}
            peer.settimeout(remaining)
            try:
                result = receive_card_reply(peer, transport.MAX_PACKET, strict=strict)
                if time.monotonic() >= deadline:
                    return {"end": "expired"}
            except TimeoutError:
                return {"end": "expired"}
        if not isinstance(result, dict):
            return error
        end = result.get("end")
        if strict and result.keys() != ({"end", "index"} if end == "answer" else {"end"}):
            return error
        if end == "answer":
            index = result.get("index")
            if type(index) is int and 0 <= index < len(actions):
                return {"end": end, "index": index}
        elif end in ("dismissed", "expired", "cancelled", "superseded", "clipped", "error"):
            return {"end": end}
    except (ImportError, OSError, ValueError, TypeError, OverflowError, RecursionError):
        pass
    return error


def main():
    if not sys.platform.startswith("linux") or sys.argv[1:]:
        return
    try:
        hud_hook_socket = hook_transport()
        raw = sys.stdin.buffer.read(INPUT_LIMIT + 1)
        if len(raw) <= INPUT_LIMIT:
            event = normalize_event(json.loads(raw, object_pairs_hook=unique_object), hud_hook_socket)
            if event is not None:
                hud_hook_socket.send_event(event)
    except (ImportError, OSError, ValueError, TypeError, RecursionError):
        pass


if __name__ == "__main__":
    main()
