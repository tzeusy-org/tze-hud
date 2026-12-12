#!/usr/bin/env python3
"""Synchronous PostToolBatch hook for owner HUD replies, presses and dismisses."""

import _socket
import os
import sys
import time

REPLY_TIMEOUT = 0.015
TOOK_DEADLINE = 0.040
MAX_REPLY = 12 * 1024
HEX_BYTES = b"0123456789abcdef"
REQUEST = b'{"v":1,"op":"replies"}'


def runtime_socket(pid):
    """Resolve the private hook socket with exact hud_env.runtime_socket parity."""
    if sys.platform != "linux" or type(pid) is not int or pid <= 0:
        return None
    uid = os.getuid()
    directory = os.path.join(os.path.expanduser("~"), ".cache", "tze-hud", "run")
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg and xdg.startswith("/"):
        try:
            base = xdg.rstrip("/") or "/"
            info = os.lstat(base)
            if (info.st_mode & 0o170000) == 0o040000 and info.st_uid == uid:
                directory = os.path.join(base, "tze-hud")
        except OSError:
            pass
    path = os.path.join(directory, f"claude-{pid}.sock")
    if len(os.fsencode(path)) >= 108:
        return None
    try:
        info = os.lstat(directory)
        if (info.st_mode & 0o170000) == 0o040000 and info.st_uid == uid and (info.st_mode & 0o7777) == 0o700:
            return path
    except OSError:
        pass
    return None


def peer_uid(peer):
    cred = peer.getsockopt(_socket.SOL_SOCKET, _socket.SO_PEERCRED, 12)
    return int.from_bytes(cred[4:8], sys.byteorder) if len(cred) == 12 else -1


def main():
    if sys.platform != "linux" or sys.argv[1:]:
        return
    try:
        data = sys.stdin.buffer.read()
        if b'"agent_id"' in data:
            return
        roster = (os.environ.get("TZE_HUD_ROSTER_REPLY") == "1"
                  and b'"prompt_id"' in data and b'"session_id"' in data)
        request = b'{"v":1,"op":"roster"}' if roster else REQUEST
        path = runtime_socket(os.getppid())
        if path is None:
            return
        peer = _socket.socket(_socket.AF_UNIX, _socket.SOCK_SEQPACKET)
        try:
            peer.setblocking(False)
            started = time.monotonic()
            peer.connect(path)
            if peer_uid(peer) != os.getuid() or peer.send(request) != len(request):
                return
            rem = REPLY_TIMEOUT - (time.monotonic() - started)
            if rem <= 0:
                return
            peer.settimeout(rem)
            reply = peer.recv(MAX_REPLY + 1)
            if not reply or reply == b"0" or len(reply) > MAX_REPLY or b"\n" not in reply:
                return
            token, _, out = reply.partition(b"\n")
            if roster and b":" in token:
                token, *identity = token.split(b":")
                if len(identity) != 2:
                    return
                for key, value in zip((b'"session_id"', b'"prompt_id"'), identity):
                    offset = data.find(key) + len(key)
                    field = data[offset:offset + 128].lstrip()
                    if (data.count(key) != 1 or not field.startswith(b":")
                            or not field[1:].lstrip().startswith(b'"' + value + b'"')):
                        return
            if len(token) != 16 or not out or any(b not in HEX_BYTES for b in token):
                return
            if time.monotonic() - started >= TOOK_DEADLINE:
                return
            took = b'{"v":1,"op":"took","t":"' + token + b'"}'
            peer.setblocking(False)
            if peer.send(took) != len(took):
                return
        finally:
            peer.close()
        sys.stdout.buffer.write(out)
        sys.stdout.buffer.flush()
    except OSError:
        pass


if __name__ == "__main__":
    main()
