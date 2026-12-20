"""Run a local Cargo command with cooperative target, worker and GPU admission."""

from __future__ import annotations

import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True
from _common import HostPrereqError, default_jobs, exclusive, target_lock_name, worker_slots


def main() -> int:
    """Apply the same admission to the direct Cargo recipes in justfile."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gpu", action="store_true")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    cmd = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not cmd:
        parser.error("expected command after --")
    with ExitStack() as stack:
        env = dict(os.environ)
        fds = stack.enter_context(exclusive(target_lock_name(Path.cwd())))
        requested = env.get("CARGO_BUILD_JOBS", "")
        cap = int(requested) if requested.isdecimal() and int(requested) else default_jobs()
        grant = stack.enter_context(worker_slots(cap))
        if sys.platform == "linux":
            env["CARGO_BUILD_JOBS"] = str(grant.jobs)
            env["RUST_TEST_THREADS"] = str(grant.jobs)
        if args.gpu:
            if sys.platform == "linux":
                env["LP_NUM_THREADS"] = str(min(4, grant.jobs))
            fds += stack.enter_context(exclusive("gpu"))
        return subprocess.run(cmd, env=env, pass_fds=fds + grant.fds).returncode


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except HostPrereqError as error:
        print(f"capacity: {error}", file=sys.stderr)
        raise SystemExit(2)
