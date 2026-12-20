"""Private launcher for observing the real stdio loop under controlled deadlines."""

import json
from pathlib import Path
import socket
import sys
from types import SimpleNamespace

# Delivery tests run the real hook and adapter once, with a hang guard on
# both ends. The deadline tests exercise the unmodified 15/40/50 ms limits.
HOOK_GUARD_S = 3.0
if __name__ == "__main__" and sys.argv[1:] == ["--reply-hook"]:
    sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "hud-projection" / "scripts"))
    import reply_hook

    sys.argv.pop()
    reply_hook.REPLY_TIMEOUT = reply_hook.TOOK_DEADLINE = HOOK_GUARD_S
    raise SystemExit(reply_hook.main())


sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import hud_mcp_stdio as stdio  # noqa: E402
import hud_reply_lane  # noqa: E402

PRODUCTION_RESERVATION_S = hud_reply_lane.RESERVATION_S


class FixtureAdapter(stdio.Adapter):
    def frames(self):
        if settings["short"] is not None and Path(settings["marker"]).exists():
            stdio.REQUEST_SECONDS = settings["short"]
        return super().frames()

    def hook_ready(self, peer):
        # Only a guarded hook sets the marker around its request. Raw
        # peers and declined roster offers exercise production expiry.
        guarded = Path(settings["reservation_guard"]).exists()
        hud_reply_lane.RESERVATION_S = HOOK_GUARD_S if guarded else PRODUCTION_RESERVATION_S
        if settings["rescope"]:
            # The in-process test checks the exact 30 s boundary. Here the
            # test controls when the subprocess crosses it, even under load.
            stdio.HOOK_RESCOPE_SECONDS = 0 if Path(settings["rescope"]).exists() else float("inf")
        return super().hook_ready(peer)

    def drive(self):
        if settings["trace"] is None:
            return super().drive()

        # An HTTP request reaching FakeHud says nothing about when the
        # adapter reaped its worker and applied the reply. Send transitions
        # on a private socket just before the real selector blocks.
        select = self.selector.select
        previous = None

        def observe(timeout):
            nonlocal previous
            lane = self.replies
            state = json.dumps({
                "active": lane.turn_active, "published": lane.published,
                "cached": [item["id"] for item in lane.cache], "unacked": lane.unacked,
                "reserved": lane.reservation is not None, "polling": lane.task() is not None,
                "idle": timeout is None, "prompt": self.presence.prompt,
                "waiting": self.presence.reply_waiting,
                "watcher": self.watcher is not None,
                "requests": [t.request.get("id") for t in self.tasks],
            }).encode()
            if state != previous:
                trace.send(state)
                previous = state
            return select(timeout)

        with socket.socket(fileno=settings["trace"]) as trace:
            trace.setblocking(False)
            self.selector.select = observe
            return super().drive()


def run_watcher(channel):
    # Keep the kernel pidfd wait, the selected session and the HTTP worker.
    # The test advances only the grace period requested by the real watcher.
    poll = stdio.select.poll()
    pidfd = int(sys.argv[2])
    exited = False

    def wait():
        nonlocal exited
        channel.sendall(b"watching")
        events = poll.poll()
        exited = any(fd == pidfd and flags & stdio.select.POLLIN for fd, flags in events)
        return events

    def grace(seconds):
        channel.sendall(json.dumps({"exited": exited, "grace": seconds}).encode())
        if channel.recv(64) != b"advance":
            raise SystemExit(1)

    stdio.select = SimpleNamespace(POLLIN=stdio.select.POLLIN,
                                   poll=lambda: SimpleNamespace(register=poll.register, poll=wait))
    stdio.time = SimpleNamespace(monotonic=stdio.time.monotonic, sleep=grace)
    return stdio.main()


if __name__ == "__main__":
    if sys.argv[1] == "--watch":
        with socket.socket(fileno=int(sys.argv.pop())) as channel:
            channel.settimeout(5)
            raise SystemExit(run_watcher(channel))

    settings = json.loads(sys.argv.pop())
    if settings["watch"] is not None or settings.get("watch_fail") is not None:
        # Forward the production --watch arguments and inherited pidfd,
        # adding one private control channel or injected spawn failure for the watcher only.
        popen = stdio.subprocess.Popen

        def launch(command, **kwargs):
            if command[2:3] == ["--watch"]:
                fail = settings.get("watch_fail")
                if fail == "oserror":
                    raise OSError("simulated watcher spawn failure")
                if fail == "exit":
                    return popen([command[0], "-c", "raise SystemExit(1)"],
                                 stdin=kwargs.get("stdin"), stdout=kwargs.get("stdout"),
                                 stderr=kwargs.get("stderr"))
                command = [command[0], __file__, *command[2:], str(settings["watch"])]
                kwargs["pass_fds"] += (settings["watch"],)
            return popen(command, **kwargs)

        stdio.subprocess.Popen = launch
    if settings["stall"] is not None:
        stdio.OUTPUT_STALL_SECONDS = settings["stall"]
    if settings["presence_seconds"] is not None:
        stdio.PRESENCE_SECONDS = settings["presence_seconds"]
    stdio.Adapter = FixtureAdapter
    raise SystemExit(stdio.main())
