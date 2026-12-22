"""Synthetic git-repo tests for tools/land single-route direct landing protocol."""
# Spec: REQ-LAND-001, REQ-LAND-002, REQ-LAND-003, REQ-LAND-004

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_gate import _git, create_synthetic_repo  # noqa: E402


REPO_ROOT = Path(__file__).resolve().parents[2]
TOOLS_SRC = REPO_ROOT / "tools"


def create_remote_and_clone(tmp: Path) -> tuple[Path, Path]:
    bare = tmp / "origin.git"
    bare.mkdir()
    _git(bare, "init", "--bare", "-q", "-b", "main")

    seed = tmp / "seed"
    create_synthetic_repo(seed)
    shutil.copy2(TOOLS_SRC / "land", seed / "tools/land")
    (seed / "tools/land").chmod(0o755)
    _git(seed, "add", "tools/land")
    _git(seed, "commit", "-q", "-m", "add tools/land\n\nReview: 1 round — initial")
    _git(seed, "remote", "add", "origin", str(bare))
    _git(seed, "push", "-q", "origin", "main")

    clone = tmp / "work"
    _git(tmp, "clone", "-q", str(bare), str(clone))
    _git(clone, "config", "user.name", "Worker Agent")
    _git(clone, "config", "user.email", "worker@example.com")
    _git(clone, "config", "commit.gpgsign", "false")
    return bare, clone


def _run_land(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(repo / "tools/land"), *args],
        cwd=str(repo),
        env=dict(os.environ),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        close_fds=True,
    )


class LandProtocolTests(unittest.TestCase):
    def test_preflight_refuses_main_detached_dirty_and_bad_trailers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            _, clone = create_remote_and_clone(Path(tmp_str))

            # 1. Refuses on main
            r_main = _run_land(clone)
            self.assertNotEqual(r_main.returncode, 0)
            self.assertIn("refusing to land directly from 'main'", r_main.stderr)

            # 2. Refuses detached HEAD
            _git(clone, "checkout", "-q", "--detach", "HEAD")
            r_det = _run_land(clone)
            self.assertNotEqual(r_det.returncode, 0)
            self.assertIn("detached HEAD", r_det.stderr)

            # 3. Refuses untracked file even when status.showUntrackedFiles=no
            _git(clone, "checkout", "-q", "-b", "feat/hygiene")
            _git(clone, "config", "status.showUntrackedFiles", "no")
            (clone / "sneaky.tmp").write_text("hi\n", encoding="utf-8")
            r_untracked = _run_land(clone)
            self.assertNotEqual(r_untracked.returncode, 0)
            self.assertIn("uncommitted or untracked", r_untracked.stderr)
            (clone / "sneaky.tmp").unlink()

            # 4. Refuses missing Review trailer
            (clone / "note.txt").write_text("hello\n", encoding="utf-8")
            _git(clone, "add", "note.txt")
            _git(clone, "commit", "-q", "-m", "missing trailer")
            r_missing = _run_land(clone)
            self.assertNotEqual(r_missing.returncode, 0)
            self.assertIn("Review:", r_missing.stderr)

            # 5. Refuses Review: none on high-risk paths
            for idx, hr_path in enumerate(
                (
                    "tools/helper.txt",
                    ".github/workflows/release-windows.yml",
                    "app/tze_hud_app/minisign.pub",
                )
            ):
                _git(clone, "checkout", "-q", "-b", f"feat/high-risk-{idx}", "origin/main")
                target = clone / hr_path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text("risky\n", encoding="utf-8")
                _git(clone, "add", hr_path)
                _git(clone, "commit", "-q", "-m", f"touch {hr_path}\n\nReview: none — trivial")
                r_hr = _run_land(clone)
                self.assertNotEqual(r_hr.returncode, 0)
                self.assertIn("high-risk paths", r_hr.stderr)
                self.assertIn(hr_path, r_hr.stderr)

            # 6. Refuses Review: none when deleting a test file
            _git(clone, "checkout", "-q", "-b", "feat/del-test", "origin/main")
            _git(clone, "rm", "-q", "tests/test_smoke.py")
            _git(clone, "commit", "-q", "-m", "rm test\n\nReview: none — cleanup")
            r_del = _run_land(clone)
            self.assertNotEqual(r_del.returncode, 0)
            self.assertIn("deletes/renames tests", r_del.stderr)

    def test_scope_review_and_removes_requirements_trailers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            _, clone = create_remote_and_clone(Path(tmp_str))

            # Adding a REQ without Scope-Review fails
            _git(clone, "checkout", "-q", "-b", "feat/add-req")
            spec = clone / "docs/engineering/spec.md"
            spec.write_text(
                "# Synthetic Spec\n\n- `REQ-SYN-001`: Synthetic invariant.\n"
                "- `REQ-SYN-002`: New req. [UNBUILT: test]\n",
                encoding="utf-8",
            )
            _git(clone, "add", str(spec))
            _git(clone, "commit", "-q", "-m", "add req\n\nReview: 1 round — checked")
            r_no_scope = _run_land(clone)
            self.assertNotEqual(r_no_scope.returncode, 0)
            self.assertIn("Scope-Review:", r_no_scope.stderr)

            # Amending with Scope-Review succeeds and lands!
            _git(
                clone,
                "commit",
                "--amend",
                "-q",
                "-m",
                "add req\n\nReview: 1 round — checked\nScope-Review: verified unique",
            )
            r_ok = _run_land(clone)
            self.assertEqual(r_ok.returncode, 0, r_ok.stdout + r_ok.stderr)

            # Removing a REQ without Removes-Requirements fails
            _git(clone, "checkout", "-q", "-b", "feat/rm-req")
            spec.write_text("# Synthetic Spec\n\n- `REQ-SYN-001`: Synthetic invariant.\n", encoding="utf-8")
            _git(clone, "add", str(spec))
            _git(clone, "commit", "-q", "-m", "drop req\n\nReview: 1 round — checked")
            r_no_rm = _run_land(clone)
            self.assertNotEqual(r_no_rm.returncode, 0)
            self.assertIn("Removes-Requirements:", r_no_rm.stderr)

            # Amending with Removes-Requirements lands cleanly
            _git(
                clone,
                "commit",
                "--amend",
                "-q",
                "-m",
                "drop req\n\nReview: 1 round — checked\nRemoves-Requirements: REQ-SYN-002",
            )
            r_rm_ok = _run_land(clone)
            self.assertEqual(r_rm_ok.returncode, 0, r_rm_ok.stdout + r_rm_ok.stderr)

    def test_multi_commit_squash_private_fetch_and_conflict_restores_branch(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bare, clone = create_remote_and_clone(tmp)

            # Ensure FETCH_HEAD does not exist before land and is not written by land.
            fetch_head = clone / ".git/FETCH_HEAD"
            if fetch_head.exists():
                fetch_head.unlink()

            _git(clone, "checkout", "-q", "-b", "feat/squash")
            (clone / "a.txt").write_text("one\n", encoding="utf-8")
            _git(clone, "add", "a.txt")
            _git(clone, "commit", "-q", "-m", "first part")
            (clone / "b.txt").write_text("two\n", encoding="utf-8")
            _git(clone, "add", "b.txt")
            _git(clone, "commit", "-q", "-m", "tip subject\n\nBody text.\n\nReview: none — tiny text files")

            before_main = _git(bare, "rev-parse", "refs/heads/main").stdout.strip()
            res = _run_land(clone)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertFalse(fetch_head.exists(), "land must never write FETCH_HEAD")

            after_main = _git(bare, "rev-parse", "refs/heads/main").stdout.strip()
            # Exactly 1 commit added on main (squashed!)
            parents = _git(bare, "rev-list", f"{before_main}..{after_main}").stdout.splitlines()
            self.assertEqual(len(parents), 1)
            msg = _git(bare, "log", "-1", "--format=%B", after_main).stdout
            self.assertIn("tip subject", msg)
            self.assertIn("Included commits:\n- first part", msg)
            self.assertIn("Review: none — tiny text files", msg)

            # Conflict leaves caller branch untouched
            _git(clone, "checkout", "-q", "-b", "feat/conflict", before_main)
            (clone / "a.txt").write_text("conflicting\n", encoding="utf-8")
            _git(clone, "add", "a.txt")
            _git(clone, "commit", "-q", "-m", "conflict change\n\nReview: none — test")
            conflict_tip = _git(clone, "rev-parse", "HEAD").stdout.strip()
            r_conf = _run_land(clone)
            self.assertNotEqual(r_conf.returncode, 0)
            self.assertIn("conflicted or failed", r_conf.stderr)
            self.assertEqual(_git(clone, "rev-parse", "HEAD").stdout.strip(), conflict_tip)
            self.assertEqual(_git(clone, "status", "--porcelain").stdout, "")

    def test_noop_gate_rejected_and_concurrent_push_retries_and_hard_reject_fails_fast(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bare, clone = create_remote_and_clone(tmp)

            # 1. No-op gate exiting 0 without writing gate-pass marker is refused!
            _git(clone, "checkout", "-q", "-b", "feat/noop-gate")
            (clone / "tools/gate").write_text("#!/usr/bin/env python3\nimport sys\nsys.exit(0)\n", encoding="utf-8")
            (clone / "tools/gate").chmod(0o755)
            _git(clone, "add", "tools/gate")
            _git(clone, "commit", "-q", "-m", "noop gate\n\nReview: 1 round — testing refusal")
            r_noop = _run_land(clone)
            self.assertNotEqual(r_noop.returncode, 0)
            self.assertIn("missing verified gate-pass marker", r_noop.stderr)

            # 2. Hard remote rejection (main does NOT move) fails immediately with remote error!
            hook = bare / "hooks/pre-receive"
            hook.write_text("#!/bin/sh\necho 'REMOTE_POLICY_DENIED' >&2\nexit 1\n", encoding="utf-8")
            hook.chmod(0o755)
            _git(clone, "checkout", "-q", "-b", "feat/rejected", "origin/main")
            (clone / "ok.txt").write_text("ok\n", encoding="utf-8")
            _git(clone, "add", "ok.txt")
            _git(clone, "commit", "-q", "-m", "ok change\n\nReview: none — ok")
            r_rej = _run_land(clone)
            self.assertNotEqual(r_rej.returncode, 0)
            self.assertIn("did not advance", r_rej.stderr)
            self.assertIn("REMOTE_POLICY_DENIED", r_rej.stderr)
            hook.unlink()

            # 3. Concurrent advance on origin/main mid-gate triggers retry & lands!
            peer = tmp / "peer"
            _git(tmp, "clone", "-q", str(bare), str(peer))
            _git(peer, "config", "user.name", "Peer")
            _git(peer, "config", "user.email", "peer@example.com")
            _git(peer, "config", "commit.gpgsign", "false")

            # Use a one-shot marker inside test_smoke.py that pushes a peer commit on attempt 1!
            marker_file = tmp / "pushed-once"
            _git(clone, "checkout", "-q", "-b", "feat/race", "origin/main")
            race_test = (
                "# Spec: REQ-SYN-001\n"
                "import os, pathlib, subprocess, unittest\n"
                "class Race(unittest.TestCase):\n"
                "    def test_trigger_once(self):\n"
                f"        m = pathlib.Path({str(marker_file)!r})\n"
                "        if not m.exists():\n"
                "            m.write_text('1')\n"
                f"            peer = {str(peer)!r}\n"
                "            pathlib.Path(peer, 'peer.txt').write_text('from peer\\n')\n"
                "            subprocess.run(['git', 'add', 'peer.txt'], cwd=peer, check=True)\n"
                "            subprocess.run(['git', '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'peer'], cwd=peer, check=True)\n"
                "            subprocess.run(['git', 'push', '-q', 'origin', 'main'], cwd=peer, check=True)\n"
                "        self.assertTrue(True)\n"
            )
            (clone / "tests/test_smoke.py").write_text(race_test, encoding="utf-8")
            _git(clone, "add", "tests/test_smoke.py")
            _git(clone, "commit", "-q", "-m", "race test\n\nReview: 1 round — race")
            r_race = _run_land(clone)
            self.assertEqual(r_race.returncode, 0, r_race.stdout + r_race.stderr)
            self.assertIn("attempt 2/", r_race.stdout)
            self.assertIn("SUCCESS landed", r_race.stdout)
            # Both peer.txt and race commit landed cleanly!
            self.assertIn("peer.txt", _git(bare, "ls-tree", "--name-only", "main").stdout.splitlines())

    def test_mid_gate_branch_commit_preserved_and_lock_fd_closed_in_children(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bare, clone = create_remote_and_clone(tmp)
            _git(clone, "checkout", "-q", "-b", "feat/mid-gate")

            # During the gate, simulate a new commit arriving on feat/mid-gate AND verify
            # no open file descriptor in the test child points to tze-land.lock!
            hook_test = (
                "# Spec: REQ-SYN-001\n"
                "import os, pathlib, subprocess, unittest\n"
                "class MidGate(unittest.TestCase):\n"
                "    def test_lock_fd_closed_and_mid_gate_commit(self):\n"
                "        fd_dir = pathlib.Path('/proc/self/fd')\n"
                "        if fd_dir.is_dir():\n"
                "            for entry in fd_dir.iterdir():\n"
                "                try:\n"
                "                    target = os.readlink(entry)\n"
                "                except OSError:\n"
                "                    continue\n"
                "                self.assertNotIn('tze-land.lock', target)\n"
                f"        clone = {str(clone)!r}\n"
                "        marker = pathlib.Path(clone, 'extra.txt')\n"
                "        if not marker.exists():\n"
                "            marker.write_text('later work\\n')\n"
                "            subprocess.run(['git', 'add', 'extra.txt'], cwd=clone, check=True)\n"
                "            subprocess.run(['git', '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'mid-gate work'], cwd=clone, check=True)\n"
            )
            (clone / "tests/test_smoke.py").write_text(hook_test, encoding="utf-8")
            _git(clone, "add", "tests/test_smoke.py")
            _git(clone, "commit", "-q", "-m", "base work\n\nReview: 1 round — checked")

            res = _run_land(clone)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn("gained new commits mid-gate", res.stdout)
            self.assertIn("git rebase --onto", res.stdout)
            # Mid-gate commit is still intact on the local branch!
            self.assertEqual(_git(clone, "log", "-1", "--format=%s").stdout.strip(), "mid-gate work")

    def test_mid_gate_dirty_worktree_and_branch_switch_never_clobber(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bare, clone = create_remote_and_clone(tmp)
            _git(clone, "checkout", "-q", "-b", "feat/dirty-mid")

            # Dirty uncommitted edit made mid-gate must NEVER be wiped by git reset --hard!
            dirty_test = (
                "# Spec: REQ-SYN-001\n"
                "import pathlib, unittest\n"
                "class DirtyMid(unittest.TestCase):\n"
                "    def test_dirty(self):\n"
                f"        pathlib.Path({str(clone)!r}, 'uncommitted-keep.txt').write_text('precious\\n')\n"
            )
            (clone / "tests/test_smoke.py").write_text(dirty_test, encoding="utf-8")
            _git(clone, "add", "tests/test_smoke.py")
            _git(clone, "commit", "-q", "-m", "dirty test\n\nReview: 1 round — checked")

            res = _run_land(clone)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn("uncommitted edits mid-gate (preserved untouched)", res.stdout)
            self.assertEqual((clone / "uncommitted-keep.txt").read_text(encoding="utf-8"), "precious\n")
            (clone / "uncommitted-keep.txt").unlink()

            # Switching to another branch mid-gate updates feat/switch-mid ref without clobbering other-branch!
            _git(clone, "checkout", "-q", "-b", "other-branch", "origin/main")
            other_tip = _git(clone, "rev-parse", "HEAD").stdout.strip()
            _git(clone, "checkout", "-q", "-b", "feat/switch-mid", "origin/main")
            switch_test = (
                "# Spec: REQ-SYN-001\n"
                "import subprocess, unittest\n"
                "class SwitchMid(unittest.TestCase):\n"
                "    def test_switch(self):\n"
                f"        subprocess.run(['git', 'checkout', '-q', 'other-branch'], cwd={str(clone)!r}, check=True)\n"
            )
            (clone / "tests/test_smoke.py").write_text(switch_test, encoding="utf-8")
            _git(clone, "add", "tests/test_smoke.py")
            _git(clone, "commit", "-q", "-m", "switch test\n\nReview: 1 round — checked")
            r_sw = _run_land(clone)
            self.assertEqual(r_sw.returncode, 0, r_sw.stdout + r_sw.stderr)
            self.assertEqual(_git(clone, "symbolic-ref", "--short", "HEAD").stdout.strip(), "other-branch")
            self.assertEqual(_git(clone, "rev-parse", "refs/heads/other-branch").stdout.strip(), other_tip)

    def test_land_survives_gpgsign_config_during_rebase_and_local_pre_push_hook(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bare, clone = create_remote_and_clone(tmp)

            # Advance origin/main via peer so rebase actually replays commits.
            peer = tmp / "peer"
            _git(tmp, "clone", "-q", str(bare), str(peer))
            _git(peer, "config", "user.name", "Peer")
            _git(peer, "config", "user.email", "peer@example.com")
            _git(peer, "config", "commit.gpgsign", "false")
            (peer / "upstream.txt").write_text("up\n", encoding="utf-8")
            _git(peer, "add", "upstream.txt")
            _git(peer, "commit", "-q", "-m", "upstream\n\nReview: none — up")
            _git(peer, "push", "-q", "origin", "main")

            # Install local pre-push hook that rejects any non-HEAD push (like .githooks/pre-push).
            pre_push = clone / ".git/hooks/pre-push"
            pre_push.write_text("#!/bin/sh\necho 'LOCAL_PRE_PUSH_REJECT' >&2\nexit 1\n", encoding="utf-8")
            pre_push.chmod(0o755)

            _git(clone, "checkout", "-q", "-b", "feat/gpg-and-hook")
            (clone / "work.txt").write_text("work\n", encoding="utf-8")
            _git(clone, "add", "work.txt")
            _git(clone, "commit", "-q", "-m", "work change\n\nReview: none — tiny")

            # Enable broken commit.gpgsign in clone config after committing.
            _git(clone, "config", "commit.gpgsign", "true")
            _git(clone, "config", "gpg.program", "/bin/false")

            res = _run_land(clone)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn("SUCCESS landed", res.stdout)


if __name__ == "__main__":
    unittest.main()
