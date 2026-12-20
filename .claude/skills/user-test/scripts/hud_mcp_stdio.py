#!/usr/bin/env python3
"""Linux/WSL stdio adapter for authenticated HTTP MCP.

Four model workers and independent hook lanes share a selector. Cancellation
is local. Clean shutdown sends DELETE. On supported HUDs a pidfd watcher
allows 30s for verified recovery after death. After 404 retry once on a new
scope and mark the first successful tool reply restarted:true.
"""

from __future__ import annotations

import ctypes
import hashlib
import hmac
import http.client
import json
import os
import select
import selectors
import signal
import socket
import subprocess
import sys
import time
import unicodedata
from pathlib import Path
from urllib.parse import urlsplit

# runpy's project-root launcher does not add this script directory to sys.path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import hud_env
import hud_hook_socket
from hud_card_lane import CardLane, CardOp, tool_result
from hud_reply_lane import ReplyLane, is_reply_publish
from hud_session import SessionPresence, STATE_METHOD

REQUEST_SECONDS = 60.0
INITIALIZE_SECONDS = 3.0
INITIALIZE_TIMEOUT = "HUD initialize DNS/TCP/startup deadline exceeded (phase unavailable)"
TERM_SECONDS = 1.0
END_SECONDS = 1.0
GRACE_SECONDS = 30
CONFIRM_BACKOFFS = (0.25, 0.5, 1.0, 2.0, 4.0)
ADAPTER_DEAD = "notifications/tze-hud/adapter-dead"
ADAPTER_READY = "notifications/tze-hud/adapter-ready"
ADAPTER_CONFIRM_META_KEY = "tze-hud/adapter-confirm"
LABEL_META_KEY = "tze-hud/label"
REINIT_ID = "tze-hud-reinitialize"
SESSION_HEADER = "Mcp-Session-Id"
NO_SCOPES = "HUD build has no session scopes; ask the owner to update the HUD, then retry"
SESSION_ENDED = "HUD session ended; reconnect the tze-hud MCP server"
HOOK_RESCOPE_SECONDS = 30.0
UNSCOPED_METHODS = ("tools/list", "ping")
KILL_SECONDS = 1.0
OUTPUT_STALL_SECONDS = 5.0
MAX_WORKERS = 4
HOOK_PEERS = 64
PRESENCE_SECONDS = 1.0
MAX_REQUEST = 60 * 1024  # Leave room for headers under the runtime's whole 64KiB cap.
MAX_RESPONSE = 1024 * 1024
MAX_OUTPUT = 4 * MAX_RESPONSE
CHUNK = 16 * 1024


def failure(request_id, message="HUD connection failed"):
    return {"jsonrpc": "2.0", "id": request_id, "error": {"code": -32603, "message": message}}


def invalid_number(_):
    raise ValueError("nonfinite JSON number")


def valid_id(value):
    return type(value) in (str, int)


def recovery_proof(key, owner, endpoint, request, adapter, session):
    """Only an authenticated initialize worker handles the selected pairing key."""
    try:
        start = Path(f"/proc/{owner}/stat").read_bytes().rsplit(b")", 1)[1].split()[19].decode()
        boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
        identity = ["hud-rejoin-v1", boot, owner, start, os.getcwd(), session_label(),
                    request["params"].get("clientInfo"), endpoint["host"], endpoint["url"], adapter, session]
        return hmac.digest(key.encode(), json.dumps(identity, sort_keys=True).encode(), "sha256").hex()
    except (OSError, IndexError, ValueError):
        return None


def previous_scope(owner, endpoint, request, key):
    try:
        record = json.loads(hud_env._private_bytes(hud_env.session_path(owner), 16384))
        pid, session = record["adapter"], record["session"]
        if (record["schema"] != 1 or type(pid) is not int or pid <= 1 or not re_session(session)
                or any(record[k] != endpoint[k] for k in ("host", "url"))):
            return None
        proof = recovery_proof(key, owner, endpoint, request, pid, session)
        if proof and hmac.compare_digest(proof, record["proof"]):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return session
    except (hud_env.HudEnvError, KeyError, OSError, TypeError, ValueError, OverflowError):
        pass
    return None


def worker(parent: int | None, deadline: float) -> int:
    """Arm the deadline before IPC and auth. Only a fired watcher has no parent."""
    libc = ctypes.CDLL(None, use_errno=True)
    if parent is not None and (libc.prctl(1, signal.SIGKILL, 0, 0, 0) != 0 or os.getppid() != parent):
        return 1
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        return 1
    signal.signal(signal.SIGALRM, signal.SIG_DFL)
    signal.setitimer(signal.ITIMER_REAL, remaining)
    request_id = opened = prior = None
    notification = failed = may_have_dispatched = initializing = False
    phase = "protocol"
    try:
        data = sys.stdin.buffer.read(MAX_REQUEST + 4097)
        job = json.loads(data, parse_constant=invalid_number)
        json.dumps(job, allow_nan=False)  # Also reject exponent overflow before key loading.
        request = job["request"]
        if not isinstance(request, dict) or request.get("jsonrpc") != "2.0" or not isinstance(request.get("method"), str):
            raise ValueError("invalid worker request")
        request_id = request.get("id")
        notification = "id" not in request
        if not notification and not valid_id(request_id):
            request_id = None
            raise ValueError("invalid worker request ID")
        initializing = request["method"] == "initialize"
        ending = job.get("end") is True
        session = job.get("session")
        if session is not None and not re_session(session):
            raise ValueError("invalid session id")
        phase = "auth"
        key = hud_env.adapter_key(job["endpoint"])
        owner = job.get("owner") if initializing else None
        if owner and job.get("resume") and (prior := previous_scope(owner, job["endpoint"], request, key)):
            nonce = int.from_bytes(os.urandom(8), "big") or 1
            request["params"]["_meta"].update({
                "tze-hud/resume": prior,
                "tze-hud/adapter": nonce,
                ADAPTER_CONFIRM_META_KEY: True,
            })
        phase = "protocol"
        url = urlsplit(job["endpoint"]["url"])
        body = json.dumps(request, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()
        headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json",
                   "Accept": "application/json, text/event-stream", "Connection": "close"}
        if job["protocol"]:
            headers["MCP-Protocol-Version"] = job["protocol"]
        if session is not None:
            headers[SESSION_HEADER] = session
        connection = http.client.HTTPConnection(url.hostname, url.port, timeout=max(0.001, deadline - time.monotonic()))
        try:
            phase = "TCP"
            connection.connect()
            phase = "response/read"
            may_have_dispatched = True
            connection.request("DELETE" if ending else "POST", "/mcp",
                               body=None if ending else body, headers=headers)
            response = connection.getresponse()
            if ending:
                response.read(MAX_RESPONSE)
                sys.stdout.buffer.write(b"null")
                sys.stdout.buffer.flush()
                return 0
            if response.status == 404 and session is not None:
                # The session is unknown; the HUD refused before dispatch.
                sys.stdout.buffer.write(json.dumps({"unknown_session": True}).encode())
                sys.stdout.buffer.flush()
                return 0
            opened = response.getheader(SESSION_HEADER) if initializing else None
            if response.status != 200 and not (notification and response.status == 202):
                if response.status in (401, 403):
                    phase = "auth"
                    may_have_dispatched = False
                else:
                    phase = "HTTP"
                raise ValueError("HTTP refusal or redirect")
            raw = response.read(MAX_RESPONSE + 1)
        finally:
            connection.close()
        phase = "protocol"
        if len(raw) > MAX_RESPONSE or key.encode() in raw:
            raise ValueError("unsafe or oversized response")
        result = None if notification else json.loads(raw, parse_constant=invalid_number)
        decoded = json.dumps(result, ensure_ascii=False, allow_nan=False)
        if key in decoded or (prior and prior in decoded):
            raise ValueError("selected credential in decoded response")
        if not notification and (not isinstance(result, dict) or result.get("jsonrpc") != "2.0"
                                 or not valid_id(result.get("id")) or result.get("id") != request_id):
            raise ValueError("invalid response")
    except Exception as error:
        failed = True
        phase = "DNS lookup" if isinstance(error, socket.gaierror) else phase
        message = f"HUD initialize {phase} failed" if initializing else "HUD connection failed"
        result = None if notification else failure(request_id, message)
    # Parent owns stdout; this pipe carries one bounded private result only.
    envelope = {"response": result}
    if failed:
        envelope.update(failed=True, may_have_dispatched=may_have_dispatched)
    elif re_session(opened):
        envelope["session"] = opened
        if owner:
            envelope["proof"] = recovery_proof(key, owner, job["endpoint"], request, parent, opened)
            envelope["epoch"] = nonce if prior == opened else None
    sys.stdout.buffer.write(json.dumps(envelope, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode())
    sys.stdout.buffer.flush()
    return 1 if notification and failed else 0


class Task:
    def __init__(self, process, pidfd, request, deadline, payload):
        self.process, self.pidfd, self.request, self.deadline = process, pidfd, request, deadline
        self.payload = memoryview(payload)
        self.output = bytearray()
        self.abort_phase = self.abort_deadline = None
        self.cancelled = self.result_seen = self.retried = self.internal = self.confirm = False
        self.presence = self.card = self.reply = None
        self.model_input = False
        self.reply_ack = ()


class Adapter:
    # Session state; class defaults keep partially built fixtures unscoped.
    session = None
    init_request = None
    reinitializing = False
    watcher = ending = None
    confirm_retry = None
    owner = None  # The client process whose helpers may join this session.
    epoch = None
    restart_pending = False
    had_session = False  # Once true, no call ever goes out unscoped.
    unscoped = False  # True after initialize returned a result without Mcp-Session-Id.
    last_rescope = None
    replies = None

    def __init__(self, endpoint, pidfd):
        self.endpoint, self.pidfd = endpoint, pidfd
        owner = os.getppid()
        self.owner = owner if owner > 1 else None
        # The kernel drops the exclusive claim even on SIGKILL.
        self.claim = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        try:
            self.claim.bind(f"\0tze-hud.sessions.{os.getuid()}.{self.owner}")
        except OSError:
            self.owner = None
        self.selector = selectors.DefaultSelector()
        self.tasks = []
        self.input = bytearray()
        self.output = bytearray()
        self.output_progress = None
        self.stop = self.fatal = self.output_registered = False
        self.initializing = self.initialized = False
        self.protocol = None
        self.retry = []  # (request, deadline, retried) waiting for a session
        self.wake_read, self.wake_write = os.pipe2(os.O_NONBLOCK | os.O_CLOEXEC)
        self.old_wakeup = signal.set_wakeup_fd(self.wake_write, warn_on_full_buffer=False)
        self.old_handlers = {s: signal.getsignal(s) for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)}
        for s in self.old_handlers:
            signal.signal(s, self.terminate)
        os.set_blocking(sys.stdin.fileno(), False)
        os.set_blocking(sys.stdout.fileno(), False)
        self.selector.register(sys.stdin.fileno(), selectors.EVENT_READ, ("input", None))
        self.selector.register(self.wake_read, selectors.EVENT_READ, ("wake", None))
        self.hooks = hud_hook_socket.HookListener.open(owner, replace=self.owner is not None)
        self.peers = {}
        self.presence = SessionPresence(os.environ.get("TZE_HUD_MIRROR") == "1")
        self.cards = CardLane(self)
        self.replies = ReplyLane(self)
        if self.hooks is not None:
            self.selector.register(self.hooks.socket, selectors.EVENT_READ, ("hook_listener", None))

    def accept_hook(self):
        try:
            peer, _ = self.hooks.socket.accept()
        except OSError:
            return
        if len(self.peers) >= HOOK_PEERS:
            peer.close()
            return
        peer.setblocking(False)
        self.peers[peer] = time.monotonic() + PRESENCE_SECONDS
        self.selector.register(peer, selectors.EVENT_READ, ("hook_peer", peer))

    def close_peer(self, peer):
        self.unregister(peer)
        self.peers.pop(peer, None)
        peer.close()

    def hook_ready(self, peer):
        deadline = self.peers[peer]
        if deadline is None:
            self.cards.disconnect(peer)
            self.close_peer(peer)
            return
        try:
            event = hud_hook_socket.receive_event(peer, allow_card=True)
        except BlockingIOError:
            return
        if event is not None and event.get("op") == "card":
            if "idle" in event:
                snippet = self.presence.idle_snippet(event["idle"])
                if snippet is None:
                    self.reply_card(peer, {"end": "error"}, terminal=True)
                    return
                first_line = (session_label().splitlines() or [""])[0]
                label = "".join(char for char in first_line if unicodedata.category(char)[0] != "C")
                discriminator = hashlib.sha256(event["idle"]["session"].encode("ascii")).hexdigest()[:8]
                event["title"] = f"{discriminator} · {label.strip() or 'Session'} is idle"
                event["body"] = snippet
            if self.initialized and (self.had_session or self.unscoped):
                self.peers[peer] = None
                self.cards.offer(event, peer, deadline)
            else:
                self.reply_card(peer, {"end": "error"}, terminal=True)
            return
        if event is not None and event.get("op") in ("replies", "roster"):
            packet, expires = (self.replies.query(time.monotonic(), event["op"] == "roster")
                               if self.replies is not None and self.initialized else (b"0", None))
            sent = self.send_packet(peer, packet)
            if sent and expires is not None:
                self.peers[peer] = expires
            else:
                if not sent and expires is not None and self.replies is not None:
                    self.replies.reservation = None
                self.close_peer(peer)
            return
        if event is not None and event.get("op") == "took":
            if self.replies is not None:
                self.replies.confirm(event["t"], time.monotonic())
            self.close_peer(peer)
            return
        self.close_peer(peer)
        if event is None or not self.initialized or not (self.had_session or self.unscoped):
            return
        if (event["event"] == "SessionEnd" and not event["clear"]
                and event["session"] == self.presence.session):
            self.stop = True
            return
        prior_prompt, prior_idle = self.presence.prompt, self.presence.idle
        self.presence.event(event)
        if prior_idle is not None and self.presence.idle is not prior_idle:
            self.cards.cancel_nudge()
        if self.replies is not None:
            accepted_stop = (event["event"] == "Stop" and event["session"] == self.presence.session
                             and (event.get("prompt") == prior_prompt or self.presence.state == ("done", None)))
            self.replies.on_event(event, accepted_stop)
        if self.unscoped:
            self.presence.pending.clear()
            if (not self.reinitializing
                    and (self.last_rescope is None
                         or time.monotonic() - self.last_rescope >= HOOK_RESCOPE_SECONDS)):
                self.reinitialize(presence=True)

    @staticmethod
    def send_packet(peer, packet):
        try:
            return peer.send(packet) == len(packet)
        except OSError:
            return False

    def reply_card(self, peer, reply, *, terminal=False):
        if peer not in self.peers:
            return False
        sent = self.send_packet(peer, hud_hook_socket.packet_bytes(reply))
        if terminal or not sent:
            self.close_peer(peer)
        return sent

    def close_hooks(self):
        self.cards.shutdown()
        for peer in list(self.peers):
            self.close_peer(peer)
        if self.hooks is not None:
            self.unregister(self.hooks.socket)
            self.hooks.close()
            self.hooks = None

    def start_presence(self):
        if self.stop or not self.session or self.reinitializing or any(t.presence for t in self.tasks):
            return
        op = self.presence.take()
        if op is None:
            return
        request = {"jsonrpc": "2.0", "method": op.method, "params": op.params}
        if op.method != STATE_METHOD:
            request.update(id="tze-hud-presence", method="tools/call",
                           params={"name": op.method, "arguments": op.params})
        self.admit(request, time.monotonic() + PRESENCE_SECONDS, presence=op)

    def terminate(self, *_):
        self.stop = True

    def queue(self, response):
        request_id = response.get("id") if isinstance(response, dict) else None
        try:
            if not isinstance(response, dict) or (not valid_id(request_id) and not (request_id is None and "error" in response)):
                raise ValueError("invalid response ID")
            data = json.dumps(response, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode() + b"\n"
        except (TypeError, ValueError):
            data = json.dumps(failure(request_id if valid_id(request_id) else None), allow_nan=False).encode() + b"\n"
        if len(data) > MAX_RESPONSE or len(self.output) + len(data) > MAX_OUTPUT:
            self.stop = self.fatal = True
            return
        if not self.output:
            self.output_progress = time.monotonic()
        self.output.extend(data)
        if not self.output_registered:
            self.selector.register(sys.stdout.fileno(), selectors.EVENT_WRITE, ("output", None))
            self.output_registered = True

    def unregister(self, stream):
        try:
            self.selector.unregister(stream)
        except (KeyError, ValueError):
            pass

    def signal_task(self, task, sig):
        try:
            signal.pidfd_send_signal(task.pidfd, sig)
        except ProcessLookupError:
            pass
        except OSError:
            self.stop = self.fatal = True
            print("hud_mcp_stdio: cannot signal owned worker", file=sys.stderr)

    def abort(self, batch, *, card_failure=False):
        now = time.monotonic()
        lost_reinitialize = False
        for task in batch:
            if task.abort_phase is None:
                task.cancelled = True
                lost_reinitialize = lost_reinitialize or task.internal
                if task.presence is not None and not task.internal and not self.stop:
                    self.log_presence_failure(task.presence)
                task.abort_phase, task.abort_deadline = "term", now + TERM_SECONDS
                self.signal_task(task, signal.SIGTERM)
                job_sent = not task.payload
                if task.process.stdin is not None:
                    self.unregister(task.process.stdin)
                    task.process.stdin.close()
                    task.payload = memoryview(b"")
                if task.card is not None and card_failure and not self.stop:
                    self.cards.result(task.card, None, None, False, ambiguous=job_sent)
        if lost_reinitialize and self.reinitializing:
            # Every abort site (deadline, broken job pipe, oversized result)
            # reports here: the abandoned worker's exit no longer does.
            self.reinitialized(False)

    def admit(self, request, deadline=None, *, retried=False, internal=False,
              presence=None, card=None, card_session=None, reply=None, confirm=False):
        if not isinstance(request, dict) or request.get("jsonrpc") != "2.0" or not isinstance(request.get("method"), str):
            self.queue(failure(None, "Invalid JSON-RPC message"))
            return
        method, request_id = request["method"], request.get("id")
        has_id = "id" in request
        if has_id and not valid_id(request_id):
            self.queue(failure(None, "Invalid request ID"))
            return
        if method == "notifications/cancelled":
            params = request.get("params")
            if not has_id and isinstance(params, dict):
                wanted = params.get("requestId")
                if valid_id(wanted):
                    self.abort([t for t in self.tasks if t.presence is None and t.card is None
                                and getattr(t, "reply", None) is None and not getattr(t, "confirm", False)
                                and "id" in t.request and t.request["id"] == wanted
                                and t.request["method"] != "initialize" and not t.result_seen])
            return
        if not has_id and method in ("notifications/initialized", ADAPTER_DEAD, ADAPTER_READY) and not confirm:
            # Only the local watcher may send ADAPTER_DEAD, and only this adapter may send ADAPTER_READY.
            if method == "notifications/initialized" and self.protocol is not None:
                self.initialized = True
            return
        # Queue behind one initialize. Never fall back to an unscoped call after losing a session.
        needs_scope = self.had_session or (self.unscoped and self.initialized and method not in UNSCOPED_METHODS)
        if (not internal and not confirm and card is None and reply is None and method != "initialize"
                and (self.reinitializing or (self.session is None and not self.stop and needs_scope))):
            due = deadline if deadline is not None else time.monotonic() + REQUEST_SECONDS
            self.retry.append((request, due, retried))
            self.reinitialize()
            return
        # An abandoned re-initialize can still be exiting; its id is not live.
        foreground = presence is None and card is None and reply is None and not confirm
        pending = [t for t in self.tasks if t.presence is None and t.card is None
                   and getattr(t, "reply", None) is None and not getattr(t, "confirm", False)]
        if foreground and has_id and any(t.request.get("id") == request_id and not (internal and t.cancelled)
                                         for t in pending):
            self.queue(failure(request_id, "Request ID is already pending"))
            return
        seconds = INITIALIZE_SECONDS if method == "initialize" else REQUEST_SECONDS
        deadline = deadline if deadline is not None else time.monotonic() + seconds
        model = foreground and not internal
        if (foreground and len(pending) >= MAX_WORKERS) or time.monotonic() >= deadline:
            if has_id and model:
                self.queue(failure(request_id, "HUD request deadline or capacity exceeded"))
            return
        ready = (not self.initializing and self.protocol is None and has_id) if method == "initialize" else self.initialized
        if model and not ready:
            if has_id:
                self.queue(failure(request_id, "HUD session not ready; reconnect the tze-hud MCP server"))
            return
        if method == "initialize" and card is None:
            if not internal:
                self.init_request = request
            request = with_label(request)
        wire_request, model_input, reply_ack = (
            self.replies.augment_model_input(request) if model and self.replies is not None else (request, False, ())
        )
        session = card_session if card is not None else (None if method == "initialize" else self.session)
        try:
            payload = json.dumps({"request": wire_request, "endpoint": self.endpoint, "protocol": self.protocol,
                                  "session": session, "owner": self.owner if card is None else None,
                                  "resume": not internal and method == "initialize"},
                                 ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()
        except (TypeError, ValueError):
            if has_id and model:
                self.queue(failure(request_id))
            return
        process = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "--worker", str(os.getpid()), str(deadline)],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        try:
            pidfd = os.pidfd_open(process.pid)
        except OSError:
            process.stdin.close()  # No job/key/auth before retained identity is acquired.
            try:
                process.wait(timeout=TERM_SECONDS + KILL_SECONDS)
            except subprocess.TimeoutExpired:
                print("hud_mcp_stdio: unreaped startup worker", file=sys.stderr)
            self.stop = self.fatal = True
            return
        task = Task(process, pidfd, request, deadline, payload)
        task.retried, task.internal, task.confirm = retried, internal, confirm
        task.presence, task.card, task.reply = presence, card, reply
        task.model_input, task.reply_ack, task.session = model_input, reply_ack, session
        self.tasks.append(task)
        os.set_blocking(process.stdin.fileno(), False)
        os.set_blocking(process.stdout.fileno(), False)
        self.selector.register(process.stdin, selectors.EVENT_WRITE, ("job", task))
        self.selector.register(process.stdout, selectors.EVENT_READ, ("result", task))
        self.selector.register(pidfd, selectors.EVENT_READ, ("exit", task))
        if method == "initialize" and not internal and card is None:
            self.initializing = True
        return True

    def reinitialize(self, presence=None, *, deadline=None):
        """One internal initialize replaying the client's own, never forwarded."""
        if self.reinitializing or self.stop:
            return
        self.reinitializing = True
        self.last_rescope = time.monotonic()
        request = dict(self.init_request or {"jsonrpc": "2.0", "method": "initialize", "params": {}})
        request["id"] = REINIT_ID
        self.admit(request, deadline, internal=True, presence=presence)
        if not any(t.internal and not t.cancelled for t in self.tasks):
            self.reinitialized(False)

    def reinitialized(self, ok, error=None):
        self.reinitializing = False
        if ok:
            self.presence.resend_state()
            if self.replies is not None and self.replies.turn_active and (self.replies.published or self.replies.binding):
                self.replies.want_poll = True
        elif self.cards.pending:
            self.cards.fail_pending(CardOp("parent"))
        waiting, self.retry = self.retry, []
        for request, deadline, retried in waiting:
            if ok and not retried and not self.stop:
                self.admit(request, deadline, retried=True)
            elif not ok and self.unscoped and not self.stop and request["method"] in UNSCOPED_METHODS:
                self.admit(request, deadline, retried=retried)
            elif "id" in request:
                if isinstance(error, dict):
                    self.queue({"jsonrpc": "2.0", "id": request["id"], "error": error})
                else:
                    self.queue(failure(request["id"], error or "HUD connection failed"))

    def sync_session_record(self):
        if self.owner is None:
            return
        if not re_session(self.session):
            return hud_env.remove_session(self.owner)
        try:
            unacked = self.replies.unacked if self.replies is not None else None
            hud_env.write_session(self.owner, self.endpoint, self.session, unacked, self.proof)
        except OSError:
            print("hud_mcp_stdio: cannot record the session for helpers", file=sys.stderr)

    def set_session(self, session, envelope=None):
        if self.session is not None and session != self.session:
            self.cards.reset()
            if self.replies is not None:
                self.replies.reset_session()
        self.stop_watcher()
        self.session = session
        envelope = envelope or {}
        self.proof, self.epoch = envelope.get("proof"), envelope.get("epoch")
        meta = envelope.get("response", {}).get("result", {}).get("_meta")
        if session and isinstance(meta, dict) and meta.get("tze-hud/adapter-grace") is True:
            self.watcher = self.release_worker(watch=True)
        if self.epoch:
            self.replies.unacked = hud_env.read_session_unacked(dict(self.endpoint, owner=self.owner, session=session))
        if session is not None:
            self.had_session, self.unscoped = True, False
        self.sync_session_record()

    def stop_watcher(self):
        self.confirm_retry = None
        if self.watcher:
            if self.watcher.stdout is not None and not self.watcher.stdout.closed:
                self.unregister(self.watcher.stdout)
                self.watcher.stdout.close()
            if self.watcher.poll() is None:
                self.watcher.kill()
            self.watcher.wait()
            self.watcher = None

    def release_worker(self, *, watch):
        request = {"jsonrpc": "2.0", "method": ADAPTER_DEAD, "params": {"adapter": self.epoch or 0}}
        payload = json.dumps({"request": request, "endpoint": self.endpoint, "protocol": self.protocol,
                              "session": self.session, "end": not watch}).encode()
        args = (["--watch", str(self.pidfd), str(GRACE_SECONDS)] if watch else
                ["--worker", str(os.getpid()), str(self.ending_deadline)])
        proc = None
        try:
            proc = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), *args],
                                    pass_fds=(self.pidfd,) if watch else (), start_new_session=watch,
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE if watch else subprocess.DEVNULL,
                                    stderr=subprocess.DEVNULL)
            with proc.stdin:
                proc.stdin.write(payload)
            if watch:
                os.set_blocking(proc.stdout.fileno(), False)
                self.selector.register(proc.stdout, selectors.EVENT_READ, ("watcher_ready", proc))
            return proc
        except OSError:
            if proc is not None:
                if proc.stdout is not None and not proc.stdout.closed:
                    self.unregister(proc.stdout)
                    proc.stdout.close()
                proc.kill()
                proc.wait()
            print("hud_mcp_stdio: session cleanup unavailable", file=sys.stderr)

    def watcher_ready(self, proc):
        try:
            data = os.read(proc.stdout.fileno(), 8)
        except BlockingIOError:
            return
        except OSError:
            data = b""
        self.unregister(proc.stdout)
        proc.stdout.close()
        if proc is not self.watcher:
            return
        if data == b"1":
            if self.epoch and self.session and not self.stop:
                self.confirm_retry = (self.session, self.epoch, 0, 0.0)
                self.start_confirm(time.monotonic())
        else:
            self.stop_watcher()
            print("hud_mcp_stdio: session cleanup unavailable", file=sys.stderr)

    def start_confirm(self, now):
        if self.stop or self.confirm_retry is None or any(t.confirm for t in self.tasks):
            return
        session, epoch, attempts, next_at = self.confirm_retry
        if session != self.session or epoch != self.epoch or self.watcher is None:
            self.confirm_retry = None
            return
        if next_at is None or now < next_at:
            return
        self.confirm_retry = (session, epoch, attempts, None)
        request = {"jsonrpc": "2.0", "method": ADAPTER_READY, "params": {"adapter": epoch}}
        if not self.admit(request, now + INITIALIZE_SECONDS, confirm=True):
            self.schedule_confirm_retry(session, epoch, attempts, now)

    def schedule_confirm_retry(self, session, epoch, attempts, now):
        if self.stop or session != self.session or epoch != self.epoch or self.watcher is None:
            self.confirm_retry = None
            return
        if attempts < len(CONFIRM_BACKOFFS):
            self.confirm_retry = (session, epoch, attempts + 1, now + CONFIRM_BACKOFFS[attempts])
        else:
            self.confirm_retry = None
            print("hud_mcp_stdio: takeover confirmation failed", file=sys.stderr)

    def end_session(self):
        if self.owner is not None:
            hud_env.remove_session(self.owner)
        if self.ending is None and self.session is not None:
            self.ending_deadline = time.monotonic() + END_SECONDS
            self.ending = self.release_worker(watch=False)

    def input_ready(self):
        data = os.read(sys.stdin.fileno(), CHUNK)
        if not data:
            self.stop = True
            return
        self.input.extend(data)
        if len(self.input) > 64 * 1024:
            self.stop = self.fatal = True

    def frames(self):
        for _ in range(16):
            if self.stop or b"\n" not in self.input:
                break
            line, _, rest = self.input.partition(b"\n")
            self.input = bytearray(rest)
            accepted_at = time.monotonic()
            if len(line) > MAX_REQUEST:
                self.queue(failure(None, "Request exceeds the HUD client limit"))
                continue
            request = None
            try:
                request = json.loads(line, parse_constant=invalid_number)
                json.dumps(request, allow_nan=False)  # Finite literals can overflow Python floats.
            except (TypeError, ValueError, UnicodeError):
                request_id = request.get("id") if isinstance(request, dict) else None
                self.queue(failure(request_id if valid_id(request_id) else None, "Invalid JSON-RPC message"))
                continue
            seconds = (INITIALIZE_SECONDS if isinstance(request, dict)
                       and request.get("method") == "initialize" else REQUEST_SECONDS)
            self.admit(request, accepted_at + seconds)

    def result(self, task):
        opened = None
        worker_failed = False
        try:
            envelope = json.loads(task.output, parse_constant=invalid_number)
            json.dumps(envelope, allow_nan=False)
            if not isinstance(envelope, dict):
                raise ValueError("invalid worker envelope")
            if envelope.get("unknown_session") is True:
                if task.cancelled:
                    return
                if task.card is not None:
                    self.cards.result(task.card, None, None, True)
                    return
                if task.confirm:
                    self.confirm_retry = None
                    if not self.stop and task.session == self.session:
                        self.set_session(None)
                        self.reinitialize()
                    return
                if task.internal:
                    self.reinitialized(False)
                    return
                if task.presence is not None or task.reply is not None:
                    if not self.stop and task.session == self.session:
                        self.set_session(None)
                        self.reinitialize(presence=task.presence)
                    return
                if task.retried or self.stop:
                    if "id" in task.request:
                        self.queue(failure(task.request["id"], SESSION_ENDED))
                    return
                if task.session != self.session and self.session is not None:
                    # Refused on the old session after a re-initialize: retry now.
                    self.admit(task.request, task.deadline, retried=True)
                    return
                self.set_session(None)
                self.retry.append((task.request, task.deadline, task.retried))
                self.reinitialize()
                return
            response = envelope.get("response")
            opened = envelope.get("session")
            worker_failed = envelope.get("failed") is True
            ambiguous = worker_failed and envelope.get("may_have_dispatched") is True
            if "id" in task.request:
                if not isinstance(response, dict) or response.get("jsonrpc") != "2.0" or not valid_id(response.get("id")) or response.get("id") != task.request["id"]:
                    raise ValueError("invalid worker response")
            elif response is not None:
                raise ValueError("invalid worker notification response")
        except (TypeError, ValueError, UnicodeError):
            worker_failed = True
            ambiguous = not task.payload
            message = "HUD connection failed"
            if task.request["method"] == "initialize":
                message = (INITIALIZE_TIMEOUT if task.process.returncode == -signal.SIGALRM
                           else "HUD initialize startup/protocol failed (phase unavailable)")
            response = failure(task.request.get("id"), message)
        if task.card is not None:
            if not task.cancelled and not self.stop:
                self.cards.result(task.card, response, opened, False, ambiguous=ambiguous)
            return
        if task.confirm:
            ok = not task.cancelled and not worker_failed and task.process.returncode == 0
            if ok:
                self.confirm_retry = None
            elif self.confirm_retry is not None:
                session, epoch, attempts, _ = self.confirm_retry
                if task.session == session:
                    self.schedule_confirm_retry(session, epoch, attempts, time.monotonic())
            return
        if task.reply is not None:
            if not task.cancelled and task.session == self.session and not self.stop and self.replies is not None:
                self.replies.result(task.reply, None if worker_failed else response)
            return
        if task.internal:
            if task.cancelled:
                return  # Its failure was reported when it was abandoned.
            result = response.get("result") if not worker_failed and isinstance(response, dict) else None
            if isinstance(result, dict):
                if isinstance(opened, str):
                    self.restart_pending = self.had_session
                    self.set_session(opened, envelope)
                    self.reinitialized(True)
                else:
                    self.reinitialized(False, NO_SCOPES)
                return
            rpc_error = response.get("error") if not worker_failed and isinstance(response, dict) else None
            self.reinitialized(False, (SESSION_ENDED if self.had_session else rpc_error)
                               if isinstance(rpc_error, dict) else None)
            return
        if task.presence is not None:
            if not task.cancelled and task.session == self.session and not self.stop:
                ok = task.process.returncode == 0
                if "id" in task.request:
                    result = response.get("result") if isinstance(response, dict) else None
                    ok = ok and isinstance(result, dict) and result.get("isError") is not True
                if not ok:
                    self.log_presence_failure(task.presence)
                self.presence.acknowledged(task.presence, ok, time.monotonic())
                if ok and task.presence.method == "hud_publish" and self.replies is not None:
                    self.replies.note_publish()
            return
        if task.cancelled:
            return
        method = task.request["method"]
        if method == "initialize":
            self.initializing = False
            result = response.get("result") if isinstance(response, dict) else None
            revision = result.get("protocolVersion") if isinstance(result, dict) else None
            if isinstance(revision, str) and re_protocol(revision):
                self.protocol = revision
            if isinstance(result, dict):
                if isinstance(opened, str):
                    self.set_session(opened, envelope)
                else:
                    self.unscoped = True
                    self.last_rescope = time.monotonic()
        if self.replies is not None and not worker_failed and task.session == self.session:
            if task.model_input:
                self.replies.observe_model_input(task, response)
            elif method == "tools/call" and is_reply_publish(task.request) and tool_result(response) is not None:
                self.replies.note_publish()
        if "id" in task.request:
            if (self.restart_pending and method == "tools/call" and not worker_failed
                    and task.session == self.session and (value := tool_result(response)) is not None):
                # Preserve the worker-checked text, including nested JSON escapes.
                block = response["result"]["content"][0]
                body, _, tail = block["text"].rpartition("}")
                block["text"] = body + ("," if value else "") + '"restarted":true}' + tail
                self.restart_pending = False
            self.queue(response if isinstance(response, dict) else failure(task.request["id"]))

    @staticmethod
    def log_presence_failure(op):
        key_hash = hashlib.sha256(op.key.encode()).hexdigest()[:12]
        print(f"hud_mcp_stdio: presence delivery failed [{key_hash}]", file=sys.stderr)

    def reap(self):
        now = time.monotonic()
        for task in list(self.tasks):
            code = task.process.poll()  # Reap BEFORE output/slot reuse; pipe EOF alone is insufficient.
            if code is not None:
                # A ready child may have exited before the selector delivered all pipe bytes.
                if not task.process.stdout.closed:
                    while len(task.output) <= MAX_RESPONSE:
                        try:
                            part = os.read(task.process.stdout.fileno(), CHUNK)
                        except BlockingIOError:
                            break
                        if not part:
                            break
                        task.output.extend(part)
                # Free the slot first: a result may admit a retry or re-initialize.
                for stream in (task.process.stdin, task.process.stdout):
                    self.unregister(stream)
                    if not stream.closed:
                        stream.close()
                self.unregister(task.pidfd)
                os.close(task.pidfd)
                self.tasks.remove(task)
                self.result(task)
                continue
            if task.abort_phase == "term" and now >= task.abort_deadline:
                self.signal_task(task, signal.SIGKILL)
                task.abort_phase, task.abort_deadline = "kill", now + KILL_SECONDS
            elif task.abort_phase == "kill" and now >= task.abort_deadline:
                self.stop = self.fatal = True
                print("hud_mcp_stdio: unreaped worker; stopping admission", file=sys.stderr)
                return False
            elif task.abort_phase is None and now >= task.deadline:
                if task.internal or task.card is not None:
                    self.abort([task], card_failure=task.card is not None)
                    continue
                if task.presence is None and task.reply is None and "id" in task.request:
                    message = INITIALIZE_TIMEOUT if task.request["method"] == "initialize" else "HUD request deadline exceeded"
                    self.queue(failure(task.request["id"], message))
                if task.request["method"] == "initialize":
                    self.initializing = False
                self.abort([task])
        return True

    def drive(self):
        try:
            while True:
                if self.output and time.monotonic() - self.output_progress >= OUTPUT_STALL_SECONDS:
                    self.stop = self.fatal = True
                if self.stop:
                    self.close_hooks()
                    self.end_session()
                    self.abort(self.tasks)
                    self.output.clear()
                if not self.reap():
                    break
                if self.stop and not self.tasks:
                    break
                self.frames()
                self.start_presence()
                now = time.monotonic()
                self.start_confirm(now)
                self.cards.start(now)
                if self.replies is not None:
                    self.replies.start(now)
                for peer, expires in list(self.peers.items()):
                    if expires is not None and now >= expires:
                        self.close_peer(peer)
                deadlines = [t.abort_deadline or t.deadline for t in self.tasks]
                if self.confirm_retry is not None and self.confirm_retry[3] is not None and not self.stop:
                    deadlines.append(self.confirm_retry[3])
                deadlines.extend(expires for expires in self.peers.values() if expires is not None)
                deadlines.extend(self.cards.select_deadlines())
                if self.replies is not None:
                    deadlines.extend(self.replies.select_deadlines())
                if self.output and not self.stop:
                    deadlines.append(self.output_progress + OUTPUT_STALL_SECONDS)
                wait = max(0.0, min(deadlines) - time.monotonic()) if deadlines else None
                if b"\n" in self.input and not self.stop:
                    wait = 0
                for key, _ in self.selector.select(wait):
                    kind, task = key.data
                    if kind == "wake":
                        os.read(self.wake_read, CHUNK)
                    elif kind == "input" and not self.stop:
                        self.input_ready()
                    elif kind == "hook_listener" and not self.stop:
                        self.accept_hook()
                    elif kind == "hook_peer" and not self.stop and task in self.peers:
                        self.hook_ready(task)
                    elif kind == "watcher_ready":
                        self.watcher_ready(task)
                    elif kind == "output" and not self.stop:
                        try:
                            size = os.write(sys.stdout.fileno(), self.output[:CHUNK])
                            del self.output[:size]
                            self.output_progress = time.monotonic()
                            if not self.output:
                                self.unregister(sys.stdout.fileno())
                                self.output_registered = False
                        except BrokenPipeError:
                            self.stop = self.fatal = True
                    elif kind == "job" and not task.process.stdin.closed:
                        try:
                            size = os.write(task.process.stdin.fileno(), task.payload[:CHUNK])
                            task.payload = task.payload[size:]
                            if not task.payload:
                                self.unregister(task.process.stdin)
                                task.process.stdin.close()
                        except BrokenPipeError:
                            self.abort([task], card_failure=True)
                    elif kind == "result" and not task.process.stdout.closed:
                        data = os.read(task.process.stdout.fileno(), CHUNK)
                        task.output.extend(data)
                        if not data:
                            self.unregister(task.process.stdout)
                        if len(task.output) > MAX_RESPONSE:
                            if not task.internal and task.card is None and task.reply is None and "id" in task.request and not task.cancelled:
                                self.queue(failure(task.request["id"]))
                            self.abort([task], card_failure=True)
        finally:
            self.close_hooks()
            self.end_session()
            # Ordinary exceptions use the same ONE global TERM and ONE global KILL deadlines.
            self.abort(self.tasks)
            while self.tasks and self.reap():
                time.sleep(0.005)
            for task in self.tasks:
                for stream in (task.process.stdin, task.process.stdout):
                    if not stream.closed:
                        stream.close()
                os.close(task.pidfd)
            if self.ending is not None:
                try:
                    self.ending.wait(timeout=max(0.0, self.ending_deadline - time.monotonic()) + 0.05)
                except subprocess.TimeoutExpired:
                    self.ending.kill()
                    self.ending.wait()
            self.stop_watcher()
            signal.set_wakeup_fd(self.old_wakeup)
            for sig, handler in self.old_handlers.items():
                signal.signal(sig, handler)
            self.claim.close()
            self.selector.close()
            os.close(self.wake_read)
            os.close(self.wake_write)
        return 1 if self.fatal else 0


def re_session(value):
    """A session id is visible ASCII the adapter may send back as a header."""
    return isinstance(value, str) and 0 < len(value) <= 128 and value.isascii() and value.isprintable() and " " not in value


def session_label():
    """The working folder's name: CLAUDE_PROJECT_DIR, else the cwd."""
    folder = os.environ.get("CLAUDE_PROJECT_DIR") or os.getcwd()
    return Path(folder.rstrip("/") or "/").name


def with_label(request):
    """The initialize to send: the client's own, plus this session's label."""
    params = request.get("params")
    params = dict(params) if isinstance(params, dict) else {}
    meta = params.get("_meta")
    meta = dict(meta) if isinstance(meta, dict) else {}
    for reserved in ("tze-hud/resume", "tze.hud/parent", "tze-hud/adapter", ADAPTER_CONFIRM_META_KEY):
        meta.pop(reserved, None)
    if label := session_label():
        meta[LABEL_META_KEY] = label
    params["_meta"] = {**hud_env.project_meta(), **meta}
    return {**request, "params": params}


def re_protocol(value):
    """Only a safe negotiated revision may become an HTTP header value."""
    return bool(value) and len(value) <= 64 and value.isascii() and all(c.isalnum() or c in "-_." for c in value)


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--watch":
        # Inherited pidfd pins the adapter even if its PID is recycled.
        poll = select.poll()
        poll.register(int(sys.argv[2]), select.POLLIN)
        with open(os.devnull, "wb") as null:
            try:
                os.write(1, b"1")
            except OSError:
                pass
            os.dup2(null.fileno(), 1)
        if poll.poll()[0][1] & select.POLLIN:
            time.sleep(float(sys.argv[3]))
            return worker(None, time.monotonic() + INITIALIZE_SECONDS)
        return 1
    if len(sys.argv) == 4 and sys.argv[1] == "--worker":
        return worker(int(sys.argv[2]), float(sys.argv[3]))
    if len(sys.argv) != 1:
        print("hud_mcp_stdio: no public arguments", file=sys.stderr)
        return 2
    if sys.platform != "linux" or not hasattr(os, "pidfd_open") or not hasattr(signal, "pidfd_send_signal"):
        print("hud_mcp_stdio: Linux/WSL pidfd and parent-death support required", file=sys.stderr)
        return 1
    try:
        check = os.pidfd_open(os.getpid())
        signal.pidfd_send_signal(check, 0)
        return Adapter(hud_env.adapter_endpoint(), check).drive()
    except hud_env.HudEnvError as error:
        print(f"hud_mcp_stdio: {error}", file=sys.stderr)
    except Exception:
        print("hud_mcp_stdio: client failure", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
