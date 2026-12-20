"""Exercise admission in real subprocesses with private locks and no timing races."""

from __future__ import annotations

from contextlib import ExitStack
import fcntl
import io
import os
import runpy
import select
import socket
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
import _common  # noqa: E402


class AdmissionTests(unittest.TestCase):
    def test_phase_one_reuses_finished_build_slots_and_discards_only_finished_lint_output(self) -> None:
        from concurrent.futures import FIRST_COMPLETED, wait

        # The first build can finish only when the scheduler has queued
        # calibration. The second can finish only after calibration starts.
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
            root = Path(tmp)
            lint, tests = root / "lint", root / "tests"
            lint.mkdir()
            tests.mkdir()
            unblock, first = socket.socketpair()
            finish, second = socket.socketpair()
            for sock in (unblock, first, finish, second):
                stack.enter_context(sock)

            def observed_wait(active, *, return_when):
                self.assertEqual(len(active), 2)
                self.assertEqual(return_when, FIRST_COMPLETED)
                unblock.sendall(b"1")
                return wait(active, return_when=return_when)

            def step(name, slots, sock, action):
                code = (f"import socket, os; s=socket.socket(fileno={sock.fileno()}); "
                        f"s.settimeout(5); {action}")
                return name, [sys.executable, "-c", code], root, {"CARGO_BUILD_JOBS": str(slots)}, None

            with patch("concurrent.futures.wait", observed_wait):
                run = runpy.run_path(str(TOOLS / "gate"))["_run_parallel"]
            tasks = [
                step("lint", 2, first, "assert s.recv(1) == b'1'"),
                step("tests", 1, second, "assert s.recv(1) == b'2'"),
                step("calibration", 2, finish,
                     "s.sendall(b'2'); assert not os.path.exists('lint') and os.path.isdir('tests')"),
            ]
            results = run(tasks, jobs=3, disposable={"lint": lint},
                          pass_fds=(first.fileno(), second.fileno(), finish.fileno()))
            self.assertEqual([(r[0], r[1]) for r in results], [("lint", 0), ("tests", 0), ("calibration", 0)],
                             results)

    def test_gpu_queue_is_free_but_suite_commands_share_a_deadline(self) -> None:
        suite = runpy.run_path(str(TOOLS / "run-tests"))["_SuiteCommands"]
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, HOME=tmp):
            with patch("time.monotonic", return_value=100) as clock:
                commands = suite(Path(tmp), dict(os.environ), 10, ())
                clock.return_value += 6  # discovery and preparation
                lock = fcntl.flock

                def queued(fd, flags):
                    clock.return_value += 20
                    lock(fd, flags)

                with patch.object(fcntl, "flock", queued):
                    proc = commands.run([sys.executable, "-c", "pass"], gpu=True)
                    self.assertEqual(proc.returncode, 0)
                clock.return_value += 4
                with self.assertRaises(subprocess.TimeoutExpired):
                    commands.run([sys.executable, "-c", "pass"])

    def test_guarded_timeout_stops_cargo_before_releasing_its_lease(self) -> None:
        suite = runpy.run_path(str(TOOLS / "run-tests"))["_SuiteCommands"]
        with tempfile.TemporaryDirectory() as tmp, socket.socket() as ready, ExitStack() as stack:
            root = Path(tmp)
            ready.bind(("127.0.0.1", 0))
            ready.listen()
            ready.settimeout(10)
            cargo = root / "cargo"
            cargo.write_text(
                "#!/usr/bin/env python3\nimport socket\n"
                f"with socket.create_connection({ready.getsockname()!r}, timeout=10) as peer:\n"
                "    peer.recv(1)\n"
            )
            cargo.chmod(0o755)
            guard = TOOLS.parent / "scripts/cargo_source_guard.py"
            command = [sys.executable, "-c",
                       "import pathlib, runpy, sys; "
                       "runpy.run_path(sys.argv[1])['run_cargo'](['nextest', 'run'], pathlib.Path.cwd())",
                       str(guard)]
            env = dict(os.environ, PATH=tmp + os.pathsep + os.environ["PATH"])
            commands = suite(root, env, 10, ())
            peer = None

            def expire(_process, timeout):
                # Inject the timeout only after the real guard launched Cargo.
                nonlocal peer
                peer = stack.enter_context(ready.accept()[0])
                raise subprocess.TimeoutExpired(command, timeout)

            with patch.object(subprocess.Popen, "communicate", expire):
                with self.assertRaises(subprocess.TimeoutExpired):
                    commands.run(command)
            peer.settimeout(3)
            self.assertEqual(peer.recv(1), b"", "a surviving Cargo process still owns the connection")

    def test_queued_edit_takes_the_first_free_cpu_in_its_mask(self) -> None:
        # A long build owns the first candidate. Another edit releases a
        # different CPU. Queueing behind the build would waste the free slot.
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
            stack.enter_context(patch.dict(os.environ, HOME=tmp))
            stack.enter_context(patch.object(os, "sched_getaffinity", return_value={0, 1}))
            stack.enter_context(patch.object(_common.os, "getpid", return_value=2))
            _common._acquire(stack, "cpu-0")
            short = stack.enter_context(ExitStack())
            _common._acquire(short, "cpu-1")

            lock = fcntl.flock

            def nonblocking_only(fd, flags):
                self.assertTrue(flags & fcntl.LOCK_NB, "queued behind one arbitrary CPU")
                lock(fd, flags)

            stack.enter_context(patch.object(fcntl, "flock", nonblocking_only))
            def release(_delay):
                pause.assert_called_once()
                short.close()

            pause = stack.enter_context(patch.object(_common.time, "sleep", side_effect=release))
            log = stack.enter_context(patch("sys.stderr", new_callable=io.StringIO))
            with _common.worker_slots(2) as grant:
                self.assertEqual(grant.jobs, 1)
                self.assertIn("capacity: waiting for workers", log.getvalue())
                self.assertIsNone(_common._acquire(stack, "cpu-1", wait=False))

    def test_cargo_inherits_only_free_slots_and_gpu_ownership_ends_on_exit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = dict(os.environ, HOME=tmp, CARGO_BUILD_JOBS="10", CARGO_TARGET_DIR="out")
            locks = root / ".cache/tze-hud/capacity"
            locks.mkdir(parents=True)
            cpus = sorted(os.sched_getaffinity(0))
            # Leave just one CPU visible to the allocator, without changing
            # affinity or sleeping until a second job happens to start.
            with ExitStack() as stack:
                for cpu in cpus[1:]:
                    slot = stack.enter_context((locks / f"cpu-{cpu}.lock").open("a"))
                    fcntl.flock(slot, fcntl.LOCK_EX)
                command = [
                    sys.executable, str(TOOLS / "_capacity.py"), "--gpu", "--", sys.executable, "-c",
                    """import fcntl, os, pathlib, hashlib
assert os.environ['CARGO_BUILD_JOBS'] == os.environ['RUST_TEST_THREADS'] == '1'
target = hashlib.sha256(os.fsencode(pathlib.Path('out').resolve())).hexdigest()[:24]
for name in ('target-' + target, 'gpu', f'cpu-{min(os.sched_getaffinity(0))}'):
    with open('.cache/tze-hud/capacity/' + name + '.lock', 'r') as fd:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            continue
        raise AssertionError('unlocked ' + name)
print('{"result": 7}')
raise SystemExit(7)
""",
                ]
                proc = subprocess.run(command, env=env, cwd=root, timeout=10, capture_output=True, text=True)
                self.assertEqual(proc.returncode, 7, proc.stderr)
                self.assertEqual(proc.stdout, '{"result": 7}\n')
            for path in locks.glob("*.lock"):
                with path.open() as fd:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            # A bad lock must not silently remove the cap or run the command.
            (locks / "gpu.lock").unlink()
            (locks / "gpu.lock").symlink_to(root / "unrelated")
            proc = subprocess.run(command, env=env, cwd=root, timeout=10, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertFalse((root / "unrelated").exists())

    def test_selected_cpu_case_can_run_while_another_worktree_owns_the_gpu(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").touch()
            (root / ".config").mkdir()
            (root / ".config/nextest.toml").write_text(
                '[test-groups.gpu]\nmax-threads = 1\n[[profile.default.overrides]]\n'
                'filter = "test(=draw)"\ntest-group = "gpu"\n'
            )
            (root / "cargo").write_text("""#!/usr/bin/env python3
import fcntl, json, os, socket, sys
if sys.argv[1] == "metadata" or "--list-type" in sys.argv:
    print("{}")
    raise SystemExit(0)
action = sys.argv[2]
case = sys.argv[-1]
if action == "list":
    selected = True
    if "-E" in sys.argv:
        assert "test(=draw)" in sys.argv[sys.argv.index("-E")+1]
        selected = case == "draw"
    cases = {case: {"filter-match": {"status": "matches" if selected else "mismatch"}}}
    print(json.dumps({"rust-suites": {"demo": {"package-name": "demo", "binary-name": "demo", "testcases": cases}}}))
else:
    assert action == "run"
    if "TEST_OWNER_PORT" in os.environ:
        with socket.create_connection(("127.0.0.1", int(os.environ["TEST_OWNER_PORT"])), timeout=10) as peer:
            peer.sendall(os.getpid().to_bytes(8, "big"))
            peer.recv(1)
        raise SystemExit(0)
    if case == "draw":
        with open(".cache/tze-hud/capacity/gpu.lock") as fd:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                pass
            else:
                raise AssertionError("GPU case ran without the lease")
    print(json.dumps({"type":"test", "name":"demo::demo$"+case, "event":"ok"}))
    print("Summary [0s] 1 test run: 1 passed, 0 skipped", file=sys.stderr)
""")
            (root / "cargo").chmod(0o755)
            # SIGKILL bypasses the runner's cleanup. Keep its manifests under
            # the parent fixture until the surviving child has exited.
            env = dict(os.environ, HOME=tmp, TMPDIR=tmp, PATH=tmp + os.pathsep + os.environ["PATH"])
            env.pop("TZE_HUD_SHARED_TARGET_GUARD", None)
            cmd = [sys.executable, str(TOOLS / "run-tests"), "-p", "demo", "-j", "1"]
            locks = root / ".cache/tze-hud/capacity"
            locks.mkdir(parents=True)
            with (locks / "gpu.lock").open("a") as other:
                fcntl.flock(other, fcntl.LOCK_EX)
                cpu = subprocess.run([*cmd, "layout"], cwd=root, env=env, capture_output=True, text=True, timeout=10)
                self.assertEqual(cpu.returncode, 0, cpu.stderr)
                # Read the queue notice before unlocking. This proves admission
                # waited on the same lock without guessing a scheduling delay.
                with subprocess.Popen([*cmd, "draw"], cwd=root, env=env,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE) as gpu:
                    try:
                        log = b""
                        while b"capacity: waiting for gpu" not in log:
                            self.assertTrue(select.select([gpu.stderr], [], [], 10)[0], log)
                            chunk = os.read(gpu.stderr.fileno(), 4096)
                            self.assertTrue(chunk, log)
                            log += chunk
                        fcntl.flock(other, fcntl.LOCK_UN)
                        _, err = gpu.communicate(timeout=10)
                        self.assertEqual(gpu.returncode, 0, err)
                        self.assertIn(b"capacity: gpu wait=", err)
                    finally:
                        if gpu.poll() is None:
                            gpu.kill()

            # A cancelled runner can leave a child using its target and GPU.
            # The socket barrier keeps that exact subprocess alive for inspection.
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                listener.settimeout(10)
                listener.listen()
                env["TEST_OWNER_PORT"] = str(listener.getsockname()[1])
                with subprocess.Popen([*cmd, "draw"], cwd=root, env=env, stdout=subprocess.DEVNULL,
                                      stderr=subprocess.DEVNULL) as runner:
                    try:
                        peer, _ = listener.accept()
                        with peer, peer.makefile("rb") as channel:
                            peer.settimeout(10)
                            child = os.pidfd_open(int.from_bytes(channel.read(8), "big"))
                            self.addCleanup(os.close, child)
                            runner.kill()
                            runner.wait(timeout=5)
                            for resource in ("cpu", "target", "gpu"):
                                held = 0
                                for path in locks.glob(f"{resource}*.lock"):
                                    with path.open() as fd:
                                        try:
                                            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                                        except BlockingIOError:
                                            held += 1
                                self.assertEqual(held, 1, resource)
                            peer.shutdown(socket.SHUT_WR)
                            self.assertTrue(select.select([child], [], [], 10)[0], "child stayed live")
                            for path in locks.glob("*.lock"):
                                with path.open() as fd:
                                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    finally:
                        if runner.poll() is None:
                            runner.kill()
