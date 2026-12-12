"""Serialized primary-scope reply lane for PostToolBatch owner input delivery."""

import json
import os
import re
import secrets
import unicodedata

import hud_env
from hud_card_lane import tool_result
from hud_hook_socket import TOOL_EVENTS
from hud_session import CARD_SURFACE

REPLY_CALL_ID = "tze-hud-replies"
REPLY_WAIT_MS = 50_000
REPLY_GRACE = 5.0
RESERVATION_S = 0.05
MAX_INLINE = 2048
MAX_ITEMS = 8
PREVIEW_BYTES = 512
MAX_PACKET = 12 * 1024
HEADER = "Owner replied on the HUD (no ACK needed):"
ESCAPES = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")


def sanitize(value, *, keep_newlines=True):
    keep = "\n\t" if keep_newlines else ""
    text = ESCAPES.sub("", value)
    return "".join(c for c in text if c in keep or not unicodedata.category(c).startswith("C"))


def classify(item):
    if not isinstance(item, dict):
        return None
    item_id, surface = item.get("id"), item.get("s")
    if not isinstance(item_id, str) or not item_id or not isinstance(surface, str) or not surface:
        return None
    kind, text, action = item.get("kind"), item.get("text"), item.get("action")
    if kind == "dismiss":
        return "dismiss"
    if kind is not None:
        return None
    if isinstance(text, str):
        return "text"
    return "press" if text is None and isinstance(action, str) and action else None


def format_item(item, shape):
    head = sanitize(item["s"], keep_newlines=False)
    if isinstance(item.get("key"), str) and item["key"]:
        head += " key=" + sanitize(item["key"], keep_newlines=False)
    if shape == "dismiss":
        return f"{head}: (dismissed)", False
    if isinstance(item.get("action"), str) and item["action"]:
        head += " action=" + sanitize(item["action"], keep_newlines=False)
    if shape == "press":
        return f"{head}: (pressed)", False
    raw = item["text"].encode("utf-8", errors="replace")
    clean = sanitize(item["text"])
    if len(raw) > MAX_INLINE:
        preview = clean.encode("utf-8", errors="replace")[:PREVIEW_BYTES].decode("utf-8", errors="ignore").replace("\n", "\n  ")
        return f"{head} (first {PREVIEW_BYTES} of {len(raw)} bytes; not ACKed, read it with hud_input): {preview}", True
    return f"{head}: {clean.replace(chr(10), chr(10) + '  ')}", False


def is_reply_publish(request):
    params = request.get("params")
    if not isinstance(params, dict) or params.get("name") != "hud_publish":
        return False
    args = params.get("arguments")
    if not isinstance(args, dict):
        return False
    surface, content = args.get("surface"), args.get("content")
    return (isinstance(surface, str) and (surface.startswith("portal:") or surface == CARD_SURFACE)
            or (isinstance(content, dict) and content.get("type") == "notification"))


class ReplyLane:
    def __init__(self, adapter):
        self.adapter = adapter
        self.opted_in = os.environ.get("TZE_HUD_ROSTER_REPLY") == "1"
        self.hook_seen, self.dock_only, self.binding = False, False, None
        self.turn_active = self.published = self.want_poll = False
        self.cache, self.unacked = [], []
        self.previewed, self.model_seen = set(), set()
        self.reservation = None

    def task(self):
        return next((t for t in self.adapter.tasks if t.reply is not None), None)

    def waiter_active(self):
        return self.adapter.owner is not None and hud_env.waiter_live(self.adapter.owner)

    def expire(self, now):
        if self.reservation is not None and now >= self.reservation[3]:
            self.reservation = None

    def abort_task(self):
        task = self.task()
        if task is not None and not task.cancelled:
            self.adapter.abort([task])

    def reset_session(self):
        self.cache.clear()
        self.unacked.clear()
        self.previewed.clear()
        self.model_seen.clear()
        self.reservation = None
        self.want_poll = False
        self.abort_task()

    def drop_acked(self, ids):
        if not ids:
            return
        acked = set(ids)
        before = len(self.unacked)
        self.unacked = [i for i in self.unacked if i not in acked]
        if len(self.unacked) != before:
            self.adapter.sync_session_record()

    def sync_turn(self, waiting):
        if not self.opted_in:
            return
        presence = self.adapter.presence
        binding = ((presence.session, presence.prompt) if self.hook_seen and self.turn_active
                   and presence.state and presence.state[0] != "done"
                   and presence.prompt and presence.prompt not in presence.closed else None)
        paused = waiting or presence.state != ("working", None)
        if self.binding != binding or (binding and presence.reply_waiting != paused):
            if self.binding != binding:
                presence.reply_turn = secrets.randbits(63) if binding else None
            self.binding = binding
            self.dock_only = False
            presence.reply_waiting = paused
            self.abort_task()
            self.cache = [i for i in self.cache if i["s"] != "dock:session"]
            self.reservation = None
            presence.resend_state()
            self.want_poll = self.turn_active and (not self.cache or binding is not None)

    def on_event(self, event, accepted_stop):
        kind = event["event"]
        clear = event.get("clear") and (kind == "SessionStart"
                                        or (kind == "SessionEnd" and event["session"] == self.adapter.presence.session))
        if clear or accepted_stop:
            if clear:
                self.previewed.clear()
            self.turn_active = self.want_poll = False
            self.cache.clear()
            self.reservation = None
            self.abort_task()
        elif (kind == "UserPromptSubmit" or (kind in TOOL_EVENTS and "agent" not in event)) and (
            event["session"] == self.adapter.presence.session and event["prompt"] not in self.adapter.presence.closed
        ):
            self.turn_active = True
            if not self.cache and self.task() is None:
                self.want_poll = True

        self.sync_turn(self.opted_in and self.waiter_active())

    def note_publish(self):
        if self.dock_only:
            self.dock_only = False
            self.abort_task()
            self.want_poll = True
        self.published = True
        if not self.cache and self.task() is None:
            self.want_poll = True

    def select_deadlines(self):
        if self.reservation is not None:
            yield self.reservation[3]

    def paused(self, now):
        self.expire(now)
        waiting = self.waiter_active()
        self.sync_turn(waiting)
        if waiting:
            self.cache.clear()
            self.want_poll = False
            self.abort_task()
        return waiting

    def start(self, now):
        if self.paused(now):
            return
        dock = self.binding and not self.adapter.presence.reply_waiting
        if (self.task() is not None or self.adapter.stop or self.adapter.reinitializing
                or self.adapter.session is None or not self.turn_active or not (self.published or dock)):
            return
        if not self.want_poll:
            return
        self.want_poll = False
        ack = tuple(self.unacked)
        args = {"wait_ms": REPLY_WAIT_MS, **({"ack": list(ack)} if ack else {})}
        req = {"jsonrpc": "2.0", "id": REPLY_CALL_ID, "method": "tools/call",
               "params": {"name": "hud_input", "arguments": args}}
        self.dock_only = bool(dock and (not self.published or self.dock_only and not ack))
        if dock:
            req["params"]["_meta"] = {"tze-hud/turn": self.adapter.presence.reply_turn,
                                      "tze-hud/dock-only": self.dock_only}
        self.adapter.admit(req, now + REPLY_WAIT_MS / 1000 + REPLY_GRACE, reply=ack)

    def result(self, sent_ack, response):
        decoded = tool_result(response) if response is not None else None
        if decoded is None or not isinstance(decoded.get("items"), list):
            return
        self.drop_acked(sent_ack)
        items = decoded["items"]
        if not self.dock_only and decoded.get("remaining", 0) == 0:
            present = {i["id"] for i in items if isinstance(i, dict) and isinstance(i.get("id"), str)}
            self.previewed &= present
            self.model_seen &= present
        if self.waiter_active():
            self.cache.clear()
            self.want_poll = False
            return
        skip = set(self.unacked) | self.previewed | self.model_seen
        incoming = [i for i in items if classify(i) is not None and i["id"] not in skip]
        if self.dock_only:
            self.cache[:0] = [i for i in incoming if i["s"] == "dock:session"]
            self.want_poll = not items
        else:
            self.cache = incoming
            # Ordinary receipts must not disarm the turn's instruction wait.
            self.dock_only = bool(self.binding and items and not any(i["s"] == "dock:session" for i in incoming))
            self.want_poll = bool(self.unacked) or not items or self.dock_only

    def query(self, now, roster):
        self.hook_seen |= roster
        if (self.paused(now) or self.reservation is not None or self.adapter.session is None
                or self.adapter.reinitializing or self.adapter.stop or not self.turn_active
                or any(t.model_input for t in self.adapter.tasks)):
            return b"0", None
        skip = set(self.unacked) | self.previewed | self.model_seen
        lines, ack_ids, preview_ids, used = [], [], [], 0
        for item in self.cache:
            if item["s"] == "dock:session" and not (roster and self.binding):
                continue
            item_id = item["id"]
            if item_id in skip:
                continue
            shape = classify(item)
            if shape is None:
                continue
            line, is_preview = format_item(item, shape)
            size = len(line.encode("utf-8")) + (1 if lines else 0)
            if lines and (len(lines) >= MAX_ITEMS or used + size > MAX_INLINE):
                break
            lines.append(line)
            used += size
            (preview_ids if is_preview else ack_ids).append(item_id)
        if not lines:
            if self.published:
                self.note_publish()
            elif self.binding and self.task() is None:
                self.want_poll = True
            return b"0", None
        context = HEADER + "\n" + "\n".join(lines)
        body = json.dumps({"hookSpecificOutput": {"hookEventName": "PostToolBatch", "additionalContext": context}},
                          ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
        token = secrets.token_hex(8)
        tag = token
        if any(i["s"] == "dock:session" and i["id"] in ack_ids for i in self.cache):
            tag += ":" + ":".join(self.binding)
        packet = tag.encode("ascii") + b"\n" + body
        if len(packet) > MAX_PACKET:
            return b"0", None
        expires = now + RESERVATION_S
        self.reservation = (token, ack_ids, preview_ids, expires)
        return packet, expires

    def confirm(self, token, now):
        self.expire(now)
        if self.reservation is None or self.reservation[0] != token:
            return
        _, ack_ids, preview_ids, _ = self.reservation
        self.reservation = None
        done = set(ack_ids) | set(preview_ids)
        self.cache = [i for i in self.cache if i["id"] not in done]
        self.previewed.update(preview_ids)
        if ack_ids:
            self.unacked = list(dict.fromkeys([*self.unacked, *ack_ids]))
            self.adapter.sync_session_record()
        if self.dock_only:
            self.dock_only = False
            self.abort_task()
        self.want_poll = True

    def augment_model_input(self, request):
        params = request.get("params")
        if request.get("method") != "tools/call" or not isinstance(params, dict) or params.get("name") != "hud_input":
            return request, False, ()
        args = params.get("arguments")
        if not self.unacked or (args is not None and not isinstance(args, dict)):
            return request, True, ()
        existing = (args or {}).get("ack")
        if existing is not None and (not isinstance(existing, list) or not all(isinstance(i, str) for i in existing)):
            return request, True, ()
        merged = list(dict.fromkeys([*(existing or ()), *self.unacked]))
        updated = {**request, "params": {**params, "arguments": {**(args or {}), "ack": merged}}}
        return updated, True, tuple(self.unacked)

    def observe_model_input(self, task, response):
        decoded = tool_result(response)
        if decoded is None:
            return
        self.drop_acked(task.reply_ack)
        args = (task.request.get("params") or {}).get("arguments") or {}
        raw_ack = args.get("ack") if isinstance(args, dict) else None
        own_ack = {i for i in raw_ack if isinstance(i, str)} if isinstance(raw_ack, list) else set()
        if own_ack:
            if self.dock_only and self.published:
                self.note_publish()
            self.model_seen.update(own_ack)
            self.cache = [i for i in self.cache if i["id"] not in own_ack]
        items = decoded.get("items")
        if isinstance(items, list):
            for item in items:
                if isinstance(item, dict) and isinstance(item.get("id"), str):
                    self.model_seen.add(item["id"])
        if self.model_seen:
            self.cache = [i for i in self.cache if i["id"] not in self.model_seen]
