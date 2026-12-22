"""Synthetic unit tests for tools/check-layers, tools/check-docs, and tools/check-traceability."""
# Spec: REQ-TEST-002

from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
TOOLS_DIR = REPO_ROOT / "tools"


class CheckLayersTests(unittest.TestCase):
    def _run(self, metadata: dict) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as tmp:
            mf = Path(tmp) / "meta.json"
            mf.write_text(json.dumps(metadata), encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(TOOLS_DIR / "check-layers"), "--metadata-json", str(mf)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )

    def test_valid_dag_passes(self) -> None:
        meta = {
            "packages": [
                {"name": "tze_hud_scene", "dependencies": []},
                {"name": "tze_hud_config", "dependencies": [{"name": "tze_hud_scene", "kind": None}]},
                {"name": "tze_hud_portal", "dependencies": [{"name": "tze_hud_config", "kind": None}]},
                {"name": "tze_hud_runtime", "dependencies": [{"name": "tze_hud_portal", "kind": None}]},
            ]
        }
        res = self._run(meta)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_layer_inversion_fails(self) -> None:
        meta = {
            "packages": [
                {"name": "tze_hud_scene", "dependencies": [{"name": "tze_hud_runtime", "kind": None}]},
                {"name": "tze_hud_runtime", "dependencies": []},
            ]
        }
        res = self._run(meta)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("layer inversion", res.stderr)

    def test_disallowed_same_tier_fails(self) -> None:
        meta = {
            "packages": [
                {"name": "tze_hud_config", "dependencies": [{"name": "tze_hud_input", "kind": None}]},
                {"name": "tze_hud_input", "dependencies": []},
            ]
        }
        res = self._run(meta)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("disallowed same-tier", res.stderr)

    def test_unclassified_crate_fails(self) -> None:
        meta = {"packages": [{"name": "tze_hud_mystery", "dependencies": []}]}
        res = self._run(meta)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("unclassified workspace crate", res.stderr)

    def test_lib_dev_dep_on_app_fails(self) -> None:
        meta = {
            "packages": [
                {"name": "tze_hud_scene", "dependencies": [{"name": "tze_hud_app", "kind": "dev"}]},
                {"name": "tze_hud_app", "dependencies": []},
            ]
        }
        res = self._run(meta)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("disallowed dev-dependency", res.stderr)


class CheckDocsTests(unittest.TestCase):
    def _run(self, root: Path) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(TOOLS_DIR / "check-docs"), "--root", str(root), "--no-git"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )

    def test_valid_docs_and_anchors_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "docs/a.md").write_text(
                "# Title A\n\nSee [B](b.md#section-one) and [self](#details).\n\n## Details\n\n```bash\necho ok\n```\n",
                encoding="utf-8",
            )
            (root / "docs/b.md").write_text("# Title B\n\n## Section One\n\nHello.\n", encoding="utf-8")
            res = self._run(root)
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_missing_h1_unclosed_fence_and_broken_anchor_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "docs/bad.md").write_text(
                "No opening title\n\nSee [missing](#no-such-anchor) and [escape](../../../../etc/passwd).\n\n```python\nx = 1\n",
                encoding="utf-8",
            )
            res = self._run(root)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("missing opening '# ' H1 title", res.stderr)
            self.assertIn("broken heading anchor", res.stderr)
            self.assertIn("escapes repository root", res.stderr)
            self.assertIn("unclosed fenced code block", res.stderr)


class CheckTraceabilityTests(unittest.TestCase):
    def _run(self, root: Path) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(TOOLS_DIR / "check-traceability"), "--root", str(root)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )

    def test_cited_and_deferred_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs/engineering").mkdir(parents=True)
            (root / "tests").mkdir()
            (root / "docs/engineering/spec.md").write_text(
                "# Spec\n\n- `REQ-DEMO-001`: Must pass.\n- `REQ-DEMO-002`: Future. [UNBUILT: Slice 4]\n",
                encoding="utf-8",
            )
            (root / "tests/test_demo.py").write_text("# Spec: REQ-DEMO-001\n", encoding="utf-8")
            res = self._run(root)
            self.assertEqual(res.returncode, 0, res.stderr)

        # Sibling Rust `tests.rs` modules (included via #[cfg(test)] mod tests;) are scanned as test sources.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir(parents=True)
            (root / "crates/demo/src/server").mkdir(parents=True)
            (root / "docs/invariants.md").write_text("# Invariants\n\n- `REQ-INV-001`: Demo rule.\n", encoding="utf-8")
            (root / "crates/demo/src/server/tests.rs").write_text("// Spec: REQ-INV-001\n#[test]\nfn ok() {}\n", encoding="utf-8")
            res = self._run(root)
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_uncited_stale_and_malformed_fail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs/engineering").mkdir(parents=True)
            (root / "tests").mkdir()
            (root / "docs/engineering/spec.md").write_text(
                "# Spec\n\n- `REQ-DEMO-001`: Uncited.\n",
                encoding="utf-8",
            )
            (root / "tests/test_demo.py").write_text(
                "# Spec: REQ-DEMO-999\n# Spec: bad-id\n",
                encoding="utf-8",
            )
            res = self._run(root)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("uncited mandatory requirement REQ-DEMO-001", res.stderr)
            self.assertIn("stale Spec citation to unknown ID REQ-DEMO-999", res.stderr)
            self.assertIn("malformed Spec citation", res.stderr)


if __name__ == "__main__":
    unittest.main()
