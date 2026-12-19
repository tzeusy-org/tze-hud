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
            "TZE_HUD_PERF_ASSERT", "TZE_HUD_TEST_BUDGET_SLACK",
        )}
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


if __name__ == "__main__":
    unittest.main()
