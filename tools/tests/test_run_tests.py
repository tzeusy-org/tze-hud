"""Synthetic tests for tools/run-tests integrity and anti-false-green rules."""
# Spec: REQ-TEST-001

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
RUN_TESTS = REPO_ROOT / "tools/run-tests"


def _make_python_repo(root: Path) -> None:
    (root / "tests").mkdir(parents=True, exist_ok=True)
    (root / "tests/test_ok.py").write_text(
        "import unittest\n\nclass Ok(unittest.TestCase):\n    def test_one(self):\n        self.assertEqual(1 + 1, 2)\n",
        encoding="utf-8",
    )


class RunTestsIntegrityTests(unittest.TestCase):
    def _run(self, root: Path, *extra: str, env_overrides: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = {k: v for k, v in os.environ.items() if k not in (
            "SKIP_GPU_TESTS", "TZE_HUD_SKIP_GPU_TESTS", "RUST_TEST_THREADS",
            "NEXTEST_RETRIES", "NEXTEST_TEST_THREADS", "NEXTEST_PROFILE",
            "TZE_HUD_PERF_ASSERT", "TZE_HUD_TEST_BUDGET_SLACK", "TZE_HUD_SHARED_TARGET_GUARD",
        )}
        # Synthetic projects run under an admitted parent in the real suite.
        env["HOME"] = str(root)
        if env_overrides:
            env.update(env_overrides)
        return subprocess.run(
            [sys.executable, str(RUN_TESTS), "--root", str(root), "--python-exe", sys.executable, *extra],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )

    def test_adapter_sockets_under_deep_and_setgid_worker_scratch(self) -> None:
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            root = Path(tmp)
            long_path = root / ("worker_" * 16)
            long_path.mkdir()
            group_path = root / "group"
            group_path.mkdir()
            group_path.chmod(0o2750)
            folder = root / ".claude/skills/user-test/tests"
            folder.mkdir(parents=True)
            (folder / "test_hook.py").write_text(
                "import os, pathlib, socket, tempfile\n"
                "def test_listener():\n"
                "    with tempfile.TemporaryDirectory(prefix='hud-preflight-') as runtime:\n"
                "        path = pathlib.Path(runtime) / 'tze-hud' / f'claude-{os.getpid()}.sock'\n"
                "        path.parent.mkdir(mode=0o700)\n"
                "        assert path.parent.stat().st_mode & 0o7777 == 0o700\n"
                "        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as sock:\n"
                "            sock.bind(str(path))\n"
            )
            for scratch in (long_path, group_path):
                with self.subTest(scratch=scratch):
                    result = self._run(root, "--suite", "python-user-test", "-j", "1",
                                       env_overrides={"TMPDIR": str(scratch)})
                    self.assertEqual(result.returncode, 0, result.stderr)

    def test_partial_pytest_receipt_reports_the_shard_and_preserves_the_cause(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            folder = root / "scripts/tests"
            folder.mkdir(parents=True)
            (folder / "test_partial.py").write_text(
                "import os, pathlib, sys\n"
                "def test_partial(capfd):\n"
                "    pathlib.Path(sys.argv[1]).write_text('{')\n"
                "    with capfd.disabled(): os.write(2, b'fixture disk full')\n"
                "    os._exit(3)\n"
            )
            result = self._run(root, "--suite", "python-scripts-tests")
            self.assertNotEqual(result.returncode, 0)
            output = result.stdout + result.stderr
            self.assertIn("pytest shard 1/1 exited 3", output)
            self.assertIn("fixture disk full", output)
            self.assertNotIn("Traceback (most recent call last)", output)

    def test_gate_cannot_be_narrowed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            for selector in ("one", "--python-only", "--rust-only"):
                with self.subTest(selector=selector):
                    res = self._run(root, "--gate", selector)
                    self.assertNotEqual(res.returncode, 0)
                    self.assertIn("full suite", res.stderr)

    def test_selected_suites_shard_once_and_reject_missing_targets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            target = root / ".claude/skills/user-test/tests"
            target.mkdir(parents=True)
            (target / "test_cases.py").write_text(
                "from pathlib import Path\nimport pytest\n"
                "@pytest.mark.parametrize('i', range(13))\n"
                "def test_example(i): Path(str(i)).touch(exist_ok=False)\n"
            )
            extra = root / ".claude/skills/user-test-performance/scripts"
            extra.mkdir(parents=True)
            (extra / "test_extra.py").write_bytes((root / "tests/test_ok.py").read_bytes())
            res = self._run(root, "--jobs", "4", "--suite", "python-user-test",
                            "--suite", "python-user-test-performance")
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("2 suite(s), 0 failed, 14 passed", res.stdout)
            self.assertEqual(len(list(root.glob("[0-9]*"))), 13)
            missing = self._run(root, "--suite", "python-tests", "--suite", "python-tools")
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn("python-tools", missing.stderr)

    def test_pytest_rejects_empty_files_and_filtered_import_errors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            target = root / "scripts/tests"
            target.mkdir(parents=True)
            (target / "test_good.py").write_text("def test_good(): pass\n")
            (target / "test_empty.py").write_text("# no tests\n")
            res = self._run(root)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("test_empty.py", res.stderr)
            (root / "tests/test_error.py").write_text("raise RuntimeError('broken import')\n")
            res = self._run(root, "good")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("broken import", res.stderr)

    def test_nextest_filter_excludes_only_unselected_cases_and_checks_identities(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").touch()
            cargo = root / "cargo"
            cargo.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys, os\n"
                "assert os.environ['CARGO_BUILD_JOBS'] == '1'\n"
                "if sys.argv[1] == 'metadata':\n"
                "    print('{}'); sys.exit(0)\n"
                "if '--list-type' in sys.argv:\n"
                "    assert '-p' in sys.argv and 'demo' in sys.argv and 'binaries-only' in sys.argv\n"
                "    print('build-' + os.environ['RESULTS']); sys.exit(0)\n"
                "def manifest(flag): return open(sys.argv[sys.argv.index(flag) + 1]).read().strip()\n"
                "assert manifest('--binaries-metadata') == 'build-' + os.environ['RESULTS']\n"
                "assert manifest('--cargo-metadata') == '{}'\n"
                "if sys.argv[2] == 'list':\n"
                "    cases = {t: {'filter-match': {'status': s}} for t, s in "
                "[('a', 'matches'), ('b', 'matches'), ('other', 'mismatch')]}\n"
                "    print(json.dumps({'rust-suites': {'demo': {'package-name': 'demo', "
                "'binary-name': 'demo', 'testcases': cases}}}))\n"
                "else:\n"
                "    if os.environ['RESULTS'] == 'fail':\n"
                "        print(json.dumps({'type': 'test', 'name': 'demo::demo$a', 'event': 'failed',\n"
                "                          'stdout': 'root assertion failed\\n' + ('backtrace' * 600)}))\n"
                "        print('Summary [0s] 2 tests run: 1 passed, 1 failed, 1 skipped', file=sys.stderr)\n"
                "        sys.exit(100)\n"
                "    for name in os.getenv('RESULTS', 'ab'):\n"
                "        print(json.dumps({'type': 'test', 'name': 'demo::demo$'+name, 'event': 'ok'}))\n"
                "    print('Summary [0s] 2 tests run: 2 passed, 1 skipped', file=sys.stderr)\n"
            )
            cargo.chmod(0o755)
            path = str(root) + os.pathsep + os.environ["PATH"]
            for results, expected in (("ab", 0), ("aa", 1), ("ac", 1)):
                with self.subTest(results=results):
                    res = self._run(root, "-j", "1", "--package", "demo", "a", "b",
                                    env_overrides={"PATH": path, "RESULTS": results, "CARGO_BUILD_JOBS": "-1"})
                    self.assertEqual(res.returncode, expected, res.stderr)
                    if expected:
                        self.assertIn("mismatch", res.stderr)
                    else:
                        self.assertIn("2 passed, 0 skipped", res.stdout)

            failed = self._run(root, "-j", "1", "-p", "demo", "a", "b", env_overrides={"PATH": path, "RESULTS": "fail"})
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("root assertion failed", failed.stderr)

    def test_passing_repo_emits_strict_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            res = self._run(root, "--gate")
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("RUN_TESTS_SUMMARY: 1 suite(s), 0 failed, 1 passed, 0 skipped, 0 ignored", res.stdout)

    def test_rejects_disabled_symlink_and_unrecognized_files_under_tests(self) -> None:
        for case, setup in (
            ("disabled", lambda r: (r / "tests/test_old.py.disabled").write_text("pass\n")),
            ("unrecognized", lambda r: (r / "tests/notes.txt").write_text("hi\n")),
            ("symlink", lambda r: (r / "tests/test_link.py").symlink_to(r / "tests/test_ok.py")),
            (
                "unwired_integration_rs",
                lambda r: (
                    (r / "tests/integration").mkdir(parents=True),
                    (r / "tests/integration/it.rs").write_text("mod wired;\n"),
                    (r / "tests/integration/wired.rs").write_text(""),
                    (r / "tests/integration/orphan.rs").write_text(""),
                ),
            ),
        ):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                _make_python_repo(root)
                setup(root)
                res = self._run(root, "--gate")
                self.assertNotEqual(res.returncode, 0, f"expected failure for {case}")

    def test_rejects_zero_matching_filter(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            res = self._run(root, "does_not_match_anything")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("matched zero", res.stderr)

    def test_rejects_duplicate_test_methods_and_skips(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "tests").mkdir()
            (root / "tests/test_dup.py").write_text(
                "import unittest\nclass D(unittest.TestCase):\n"
                "    def test_a(self): pass\n"
                "    def test_a(self): pass\n",
                encoding="utf-8",
            )
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("duplicate test method", res.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "tests").mkdir()
            (root / "tests/test_skip.py").write_text(
                "import unittest\nclass S(unittest.TestCase):\n"
                "    @unittest.skip('nope')\n"
                "    def test_s(self): pass\n",
                encoding="utf-8",
            )
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)

    def test_gate_allows_lowering_limits_and_refuses_raising(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            res_low = self._run(root, "--gate", "--timeout-secs", "30", "--budget-secs", "10")
            self.assertEqual(res_low.returncode, 0, res_low.stderr)

            res_high_t = self._run(root, "--gate", "--timeout-secs", "999")
            self.assertNotEqual(res_high_t.returncode, 0)
            self.assertIn("exceeds gate default", res_high_t.stderr)

            res_high_b = self._run(root, "--gate", "--budget-secs", "999")
            self.assertNotEqual(res_high_b.returncode, 0)
            self.assertIn("exceeds gate default", res_high_b.stderr)

    def test_refuses_forbidden_env_controls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            res = self._run(root, env_overrides={"NEXTEST_RETRIES": "3"})
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("forbidden control", res.stderr)

    def test_rejects_nextest_retries_and_rust_ignore_attribute(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / ".config").mkdir()
            (root / ".config/nextest.toml").write_text("[profile.default]\nretries = 2\n", encoding="utf-8")
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("retries=2 forbidden", res.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / ".config").mkdir()
            (root / ".config/nextest.toml").write_text(
                '[profile.default]\nretries = { backoff = "fixed", count = 2 }\n', encoding="utf-8"
            )
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("retries.count=2 forbidden", res.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / "crates/demo/src").mkdir(parents=True)
            (root / "crates/demo/src/lib.rs").write_text(
                '#[test]\n#[cfg_attr(target_os = "linux", ignore)]\nfn bad() {}\n', encoding="utf-8"
            )
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("#[ignore] attribute forbidden", res.stderr)

        # Empty test file with 0 cases fails even when a sibling test file has passing tests!
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / "tests/test_empty.py").write_text("# zero tests here\n", encoding="utf-8")
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("executed 0 cases", res.stderr)

    def test_audits_crate_tests_python_roots_and_non_member_cargo_packages(self) -> None:
        # 1. Commented #[path], mod-name spoofing, and nested uncompiled .rs files fail in crates/*/tests/.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / "crates/demo/tests/it").mkdir(parents=True)
            (root / "crates/demo/tests/nested").mkdir(parents=True)
            (root / "crates/demo/tests/it/main.rs").write_text(
                '#[path = "../wired.rs"]\nmod spoofed;\n// #[path = "../commented.rs"]\n// mod commented;\n',
                encoding="utf-8",
            )
            (root / "crates/demo/tests/wired.rs").write_text("#[test]\nfn ok() {}\n", encoding="utf-8")
            (root / "crates/demo/tests/spoofed.rs").write_text("#[test]\nfn spoof() {}\n", encoding="utf-8")
            (root / "crates/demo/tests/commented.rs").write_text("#[test]\nfn comm() {}\n", encoding="utf-8")
            (root / "crates/demo/tests/nested/hidden.rs").write_text("#[test]\nfn hide() {}\n", encoding="utf-8")
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            for fname in ("spoofed.rs", "commented.rs", "nested/hidden.rs"):
                self.assertIn(fname, res.stderr)

        # 2. Nested uncompiled .rs file under tests/integration/ fails.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / "tests/integration/nested").mkdir(parents=True)
            (root / "tests/integration/it.rs").write_text('#[path = "wired.rs"]\nmod wired;\n', encoding="utf-8")
            (root / "tests/integration/wired.rs").write_text("#[test]\nfn ok() {}\n", encoding="utf-8")
            (root / "tests/integration/nested/hidden.rs").write_text("#[test]\nfn hide() {}\n", encoding="utf-8")
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("nested/hidden.rs", res.stderr)

        # 3. Disabled files under tools/tests and scripts/ci plus root/broken symlinks fail.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / "tools/tests").mkdir(parents=True)
            (root / "tools/tests/test_disabled.py.bak").write_text("# hidden\n", encoding="utf-8")
            (root / "scripts/ci").mkdir(parents=True)
            (root / "scripts/ci/test_old.py.disabled").write_text("# hidden\n", encoding="utf-8")
            os.symlink("/nonexistent/target", root / "scripts/tests")
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("disabled/renamed file under tools/tests/", res.stderr)
            self.assertIn("disabled/renamed file under scripts/ci/", res.stderr)
            self.assertIn("symlink disallowed at Python test root: scripts/tests", res.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            real_tests = root / "real_tests"
            real_tests.mkdir()
            os.symlink(real_tests, root / "tests")
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("symlink disallowed at test root: tests", res.stderr)

        # 4. Non-member Cargo.toml outside [workspace].members fails, while glob members pass!
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _make_python_repo(root)
            (root / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/*"]\n', encoding="utf-8")
            (root / "crates/member_a").mkdir(parents=True)
            (root / "crates/member_a/Cargo.toml").write_text('[package]\nname = "member_a"\nversion = "0.1.0"\n', encoding="utf-8")
            ok_glob = self._run(root, "--python-only")
            self.assertEqual(ok_glob.returncode, 0, ok_glob.stderr)

            (root / "rogue").mkdir(parents=True)
            (root / "rogue/Cargo.toml").write_text('[package]\nname = "rogue"\nversion = "0.1.0"\n', encoding="utf-8")
            res = self._run(root, "--gate")
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("non-member Cargo package", res.stderr)
            self.assertIn("rogue/Cargo.toml", res.stderr)

    def test_sharded_unittest_discovery_reconciles_all_classes_without_drops(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ledger = root / "setup_ledger.txt"
            (root / "tools/tests").mkdir(parents=True)
            for idx in range(4):
                (root / f"tools/tests/test_mod_{idx}.py").write_text(
                    "import os, pathlib, unittest\n"
                    f"class Mod{idx}Tests(unittest.TestCase):\n"
                    "    @classmethod\n"
                    "    def setUpClass(cls):\n"
                    f"        with open({str(ledger)!r}, 'a', encoding='utf-8') as fh:\n"
                    "            fh.write(f'{cls.__name__}:{os.getpid()}\\n')\n"
                    "    def test_a(self):\n"
                    "        self.assertTrue(True)\n"
                    "    def test_b(self):\n"
                    "        self.assertTrue(True)\n",
                    encoding="utf-8",
                )
            # With --jobs 6, python-tools runs across 3 deterministic class-grouped shards.
            res = self._run(root, "--python-only", "--suite", "python-tools", "--jobs", "6")
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("[PASS] python-tools: passed=8 failed=0 skipped=0 ignored=0", res.stdout)
            self.assertIn("RUN_TESTS_SUMMARY: 1 suite(s), 0 failed, 8 passed, 0 skipped, 0 ignored", res.stdout)
            entries = [line.split(":") for line in ledger.read_text(encoding="utf-8").splitlines() if line]
            classes = [c for c, _ in entries]
            pids = {p for _, p in entries}
            self.assertEqual(sorted(classes), ["Mod0Tests", "Mod1Tests", "Mod2Tests", "Mod3Tests"])
            self.assertGreaterEqual(len(pids), 2, f"expected multi-shard execution across PIDs, got {entries}")

            # Sharded expectedFailure fails and preserves non-zero ignored count in summary.
            (root / "tools/tests/test_xfail.py").write_text(
                "import unittest\n"
                "class XfailTests(unittest.TestCase):\n"
                "    @unittest.expectedFailure\n"
                "    def test_x(self):\n"
                "        self.fail('boom')\n",
                encoding="utf-8",
            )
            xfail_res = self._run(root, "--python-only", "--suite", "python-tools", "--jobs", "6")
            self.assertNotEqual(xfail_res.returncode, 0)
            self.assertIn("ignored=1", xfail_res.stdout)
            (root / "tools/tests/test_xfail.py").unlink()

            # Sharded subtest failure fails (does not miscount parent as passed).
            (root / "tools/tests/test_subfail.py").write_text(
                "import unittest\n"
                "class SubFailTests(unittest.TestCase):\n"
                "    def test_sub(self):\n"
                "        with self.subTest(i=1):\n"
                "            self.assertEqual(1, 2)\n",
                encoding="utf-8",
            )
            sub_res = self._run(root, "--python-only", "--suite", "python-tools", "--jobs", "6")
            self.assertNotEqual(sub_res.returncode, 0)
            (root / "tools/tests/test_subfail.py").unlink()

            # Adding an empty test file still fails under sharded execution.
            (root / "tools/tests/test_empty_sharded.py").write_text("# no tests\n", encoding="utf-8")
            bad = self._run(root, "--python-only", "--suite", "python-tools", "--jobs", "6")
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn("executed 0 cases", bad.stderr)

            # Multi-file python-scripts-tests shards cleanly across 2 pytest workers at --jobs 6.
            (root / "scripts/tests").mkdir(parents=True)
            for idx in range(2):
                (root / f"scripts/tests/test_s_{idx}.py").write_text(
                    f"def test_ok_{idx}_a(): assert True\n"
                    f"def test_ok_{idx}_b(): assert True\n",
                    encoding="utf-8",
                )
            ps = self._run(root, "--python-only", "--suite", "python-scripts-tests", "--jobs", "6")
            self.assertEqual(ps.returncode, 0, ps.stderr)
            self.assertIn("[PASS] python-scripts-tests: passed=4 failed=0 skipped=0 ignored=0", ps.stdout)


if __name__ == "__main__":
    unittest.main()
