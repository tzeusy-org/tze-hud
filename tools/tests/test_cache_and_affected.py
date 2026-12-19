"""Synthetic tests for tools/affected-tests and 3-layer cache (dep-cache, test-reuse, FLAKY)."""
# Spec: REQ-CACHE-001, REQ-CACHE-002

from __future__ import annotations

import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "tools"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from _cache import (  # noqa: E402
    FlakyTestError,
    MAX_DEP_CACHE_ENTRIES,
    StagedSubsetBuilder,
    lookup_test_reuse_pass,
    read_gate_pass,
    record_test_reuse_outcome,
    sanitize_target_dir_external_only,
    try_publish_dep_cache,
    try_restore_dep_cache,
    write_gate_pass,
)
from test_gate import _git, create_synthetic_repo  # noqa: E402


AFFECTED = REPO_ROOT / "tools/affected-tests"


class AffectedTestsSelectionTests(unittest.TestCase):
    def _run_plan(self, root: Path, meta: dict, changed: list[str]) -> dict:
        mf = root / "meta.json"
        mf.write_text(json.dumps(meta), encoding="utf-8")
        proc = subprocess.run(
            [
                sys.executable,
                str(AFFECTED),
                "--root",
                str(root),
                "--metadata-json",
                str(mf),
                "--print-only",
                "--changed-files",
                *changed,
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
            close_fds=True,
        )
        return json.loads(proc.stdout)

    def test_graph_reverse_closure_and_root_config_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            meta = {
                "packages": [
                    {"name": "core", "manifest_path": str(root / "crates/core/Cargo.toml"), "dependencies": []},
                    {
                        "name": "mid",
                        "manifest_path": str(root / "crates/mid/Cargo.toml"),
                        "dependencies": [{"name": "core", "kind": None}],
                    },
                    {
                        "name": "app",
                        "manifest_path": str(root / "app/Cargo.toml"),
                        "dependencies": [{"name": "mid", "kind": None}],
                    },
                    {"name": "other", "manifest_path": str(root / "crates/other/Cargo.toml"), "dependencies": []},
                ]
            }
            # Changing core impacts core -> mid -> app, NOT other.
            p1 = self._run_plan(root, meta, ["crates/core/src/lib.rs"])
            self.assertFalse(p1["whole_workspace"])
            self.assertEqual(p1["rust_packages"], ["app", "core", "mid"])

            # Changing app impacts only app.
            p2 = self._run_plan(root, meta, ["app/src/main.rs"])
            self.assertFalse(p2["whole_workspace"])
            self.assertEqual(p2["rust_packages"], ["app"])

            # Changing Cargo.lock falls back to whole workspace.
            p3 = self._run_plan(root, meta, ["Cargo.lock"])
            self.assertTrue(p3["whole_workspace"])
            self.assertEqual(p3["rust_packages"], ["app", "core", "mid", "other"])


class DepCacheAndStagedBuilderTests(unittest.TestCase):
    def test_sanitize_strips_workspace_crates_keeps_external_and_handles_locks_and_corruption(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            src_target = tmp / "src-target"
            deps = src_target / "debug/deps"
            deps.mkdir(parents=True)
            (deps / "libserde-1234.rlib").write_text("ext", encoding="utf-8")
            (deps / "libtze_hud_scene-9999.rlib").write_text("ws", encoding="utf-8")
            (deps / "tze_hud_scene-9999.d").write_text("ws", encoding="utf-8")

            san = tmp / "sanitized"
            copied = sanitize_target_dir_external_only(src_target, san, {"tze_hud_scene"})
            self.assertEqual(copied, 1)
            self.assertTrue((san / "debug/deps/libserde-1234.rlib").is_file())
            self.assertFalse((san / "debug/deps/libtze_hud_scene-9999.rlib").exists())
            self.assertFalse((san / "debug/deps/tze_hud_scene-9999.d").exists())

            # Busy LOCK_EX causes immediate non-blocking fallback (returns False).
            cache_dir = tmp / "cache"
            dep_root = cache_dir / "dep-cache"
            entry = dep_root / "k1"
            (entry / "target/debug/deps").mkdir(parents=True)
            (entry / "target/debug/deps/libserde-1.rlib").write_text("ext", encoding="utf-8")
            (entry / ".manifest.json").write_text(json.dumps({"schema": 1, "key": "k1"}), encoding="utf-8")
            lock_path = dep_root / "k1.lock"
            fd = os.open(str(lock_path), os.O_RDWR | os.O_CREAT, 0o664)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                self.assertFalse(try_restore_dep_cache(cache_dir, "k1", tmp / "restore-busy"))
            finally:
                fcntl.flock(fd, fcntl.LOCK_UN)
                os.close(fd)

            # Once unlocked, restore succeeds; corrupt manifest self-heals to miss.
            self.assertTrue(try_restore_dep_cache(cache_dir, "k1", tmp / "restore-ok"))
            self.assertTrue((tmp / "restore-ok/debug/deps/libserde-1.rlib").is_file())
            (entry / ".manifest.json").write_text("{corrupt", encoding="utf-8")
            self.assertFalse(try_restore_dep_cache(cache_dir, "k1", tmp / "restore-corrupt"))
            self.assertTrue(lock_path.exists(), "lockfiles must never be unlinked")

    def test_staged_subset_builder_monotone_vs_incomparable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            target = Path(tmp_str) / "target"
            deps = target / "debug/deps"
            deps.mkdir(parents=True)
            ws_art = deps / "libcrate_a-1.rlib"
            ext_art = deps / "libserde-1.rlib"
            ws_art.write_text("ws", encoding="utf-8")
            ext_art.write_text("ext", encoding="utf-8")

            builder = StagedSubsetBuilder(target, {"crate_a", "crate_b"})
            self.assertTrue(builder.prepare_for_closure({"crate_a"}))
            self.assertTrue(builder.prepare_for_closure({"crate_a", "crate_b"}))
            self.assertTrue(ws_art.exists())
            # Shrinking/incomparable closure purges workspace artifacts, preserves external deps!
            self.assertFalse(builder.prepare_for_closure({"crate_b"}))
            self.assertFalse(ws_art.exists())
            self.assertTrue(ext_art.exists())


class TestReusePhysicalIsolationAndFlakyTests(unittest.TestCase):
    def test_sticky_fail_and_flaky_detection_invalidates_tree_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            cache_dir = Path(tmp_str) / "tze-cache"
            tree = "a" * 40
            key = "b" * 64

            write_gate_pass(cache_dir, tree_hash=tree, commit_oid="c" * 40, host_digest="h", suites=1, passed=1)
            self.assertIsNotNone(read_gate_pass(cache_dir, tree, "h"))

            # First failure records sticky .fail and invalidates tree-pass.
            record_test_reuse_outcome(cache_dir, key=key, tree_hash=tree, passed=False, evidence={"rc": 1})
            self.assertIsNone(read_gate_pass(cache_dir, tree, "h"))
            self.assertIsNone(lookup_test_reuse_pass(cache_dir, key))

            # Subsequent pass on the same key MUST raise FlakyTestError and keep .fail intact!
            with self.assertRaises(FlakyTestError):
                record_test_reuse_outcome(cache_dir, key=key, tree_hash=tree, passed=True, evidence={"rc": 0})
            self.assertTrue((cache_dir / "test-reuse" / f"{key}.fail").is_file())
            self.assertFalse((cache_dir / "test-reuse" / f"{key}.pass").exists())

    def test_gate_physical_isolation_catches_undeclared_file_read_and_detects_flaky_under_no_reuse(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            repo = tmp / "repo"

            # 1. Narrowed test declaring `# test-reuse: inputs data/allowed.txt` fails with ENOENT if reading data/undeclared.txt!
            bad_iso_test = (
                "# Spec: REQ-SYN-001\n"
                "# test-reuse: inputs data/allowed.txt\n"
                "import pathlib, unittest\n"
                "class Iso(unittest.TestCase):\n"
                "    def test_reads_undeclared(self):\n"
                "        self.assertEqual(pathlib.Path('data/allowed.txt').read_text().strip(), 'ok')\n"
                "        # Undeclared file must fail with ENOENT inside isolated view!\n"
                "        pathlib.Path('data/undeclared.txt').read_text()\n"
            )
            create_synthetic_repo(repo, test_body=bad_iso_test)
            (repo / "data").mkdir()
            (repo / "data/allowed.txt").write_text("ok\n", encoding="utf-8")
            (repo / "data/undeclared.txt").write_text("secret\n", encoding="utf-8")
            _git(repo, "add", "data")
            _git(repo, "commit", "-q", "-m", "add data\n\nReview: 1 round — test")

            r_iso = subprocess.run(
                [sys.executable, str(repo / "tools/gate"), "--repo", str(repo)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(r_iso.returncode, 1)
            self.assertIn("FileNotFoundError", r_iso.stderr)

            # 2. Flaky test (fails first run, passes second run via external toggle) is caught as FLAKY even with --no-reuse!
            toggle = tmp / "flaky-toggle"
            flaky_test = (
                "# Spec: REQ-SYN-001\n"
                "import pathlib, unittest\n"
                "class Flake(unittest.TestCase):\n"
                "    def test_flip(self):\n"
                f"        p = pathlib.Path({str(toggle)!r})\n"
                "        if not p.exists():\n"
                "            p.write_text('1')\n"
                "            self.fail('first run fails')\n"
            )
            (repo / "tests/test_smoke.py").write_text(flaky_test, encoding="utf-8")
            _git(repo, "add", "tests/test_smoke.py")
            _git(repo, "commit", "-q", "-m", "flaky test\n\nReview: 1 round — test")

            r1 = subprocess.run(
                [sys.executable, str(repo / "tools/gate"), "--repo", str(repo), "--no-reuse"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(r1.returncode, 1)

            r2 = subprocess.run(
                [sys.executable, str(repo / "tools/gate"), "--repo", str(repo), "--no-reuse"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(r2.returncode, 1)
            self.assertIn("FLAKY:", r2.stderr)

            # 3. Changing --timeout-secs cannot bypass sticky .fail / FLAKY or forge gate-pass!
            r3 = subprocess.run(
                [sys.executable, str(repo / "tools/gate"), "--repo", str(repo), "--timeout-secs", "299"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(r3.returncode, 1)
            self.assertIn("FLAKY:", r3.stderr)
            tree = _git(repo, "rev-parse", "HEAD^{tree}").stdout.strip()
            self.assertFalse((repo / ".git/tze-cache/gate-pass" / tree).exists())

    def test_real_host_tools_manifest_supports_cargo_fmt_mold_link_and_venv_python(self) -> None:
        sys.path.insert(0, str(REPO_ROOT / "tools"))
        from _common import build_curated_host_tools, discover_offline_stores, read_toolchain_spec

        tc, _ = read_toolchain_spec(REPO_ROOT)
        stores = discover_offline_stores(REPO_ROOT, os.environ, require_cargo=True, require_python_deps=True, require_lvp=True)
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            curated = tmp / "bin"
            build_curated_host_tools(
                REPO_ROOT / "tools/host-tools.json",
                curated,
                toolchain_channel=tc,
                caller_env=os.environ,
                python_override=stores.python_exe,
            )
            cenv = {"PATH": str(curated), "HOME": str(tmp), "LC_ALL": "C"}
            # 1. cargo fmt works inside curated PATH
            p_fmt = subprocess.run(["cargo", "fmt", "--version"], env=cenv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            self.assertEqual(p_fmt.returncode, 0, p_fmt.stderr)
            # 2. cc + as + ld.mold links a minimal C binary inside curated PATH
            c_src = tmp / "hello.c"
            c_out = tmp / "hello"
            c_src.write_text("int main(void) { return 0; }\n", encoding="utf-8")
            p_cc = subprocess.run(["cc", "-fuse-ld=mold", str(c_src), "-o", str(c_out)], env=cenv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            self.assertEqual(p_cc.returncode, 0, p_cc.stderr)
            # 3. curated python3 retains offline venv packages
            p_py = subprocess.run(["python3", "-c", "import pytest, grpc, PIL, blake3"], env=cenv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            self.assertEqual(p_py.returncode, 0, p_py.stderr)


if __name__ == "__main__":
    unittest.main()
