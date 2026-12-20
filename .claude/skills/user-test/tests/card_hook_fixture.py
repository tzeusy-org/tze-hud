"""Observe a real card hook switching from admission to the answer wait."""

from contextlib import contextmanager
from pathlib import Path
import runpy
import socket
import sys
import time


@contextmanager
def observed_card_hook(hook, payload, env, *, answer_at=None):
    from test_hud_pair import hook_process

    # Keep the hook's stdout, stderr and actual card socket untouched.
    path = str(Path(env["XDG_RUNTIME_DIR"]) / "answer-wait.sock")
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as ready:
        ready.bind(path)
        ready.settimeout(3)
        command = [sys.executable, __file__, str(hook), path]
        if answer_at is not None:
            command.append(str(answer_at))
        with hook_process(payload, env, hook=hook, command=command) as proc:
            yield proc, lambda: float(ready.recv(64))


def run(hook, path, answer_at=None):
    sys.argv = [hook]
    sys.path.insert(0, str(Path(hook).parent))
    now = 0.0
    if answer_at is not None:
        time.monotonic = lambda: now
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as ready:
        ready.connect(path)
        admission_peer = None

        def observe(frame, event, method):
            nonlocal admission_peer, now
            if event != "c_call" or method.__name__ not in ("recv", "recvmsg"):
                return
            peer = method.__self__
            if peer is not admission_peer:
                admission_peer = peer
                return
            # The hook has parsed admission and armed the second receive.
            sys.setprofile(None)
            if answer_at is not None:
                now = float(answer_at)
            ready.send(str(peer.gettimeout()).encode())

        sys.setprofile(observe)
        runpy.run_path(hook, run_name="__main__")


if __name__ == "__main__":
    run(*sys.argv[1:])
