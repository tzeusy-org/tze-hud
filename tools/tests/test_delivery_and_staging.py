"""Synthetic tests for tools/stage, tools/check-compatibility, tools/release-build, and tools/verify-release."""
# Spec: REQ-STAGE-001, REQ-COMPAT-001, REQ-REL-001

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_gate import _git, create_synthetic_repo  # noqa: E402


REPO_ROOT = Path(__file__).resolve().parents[2]
TOOLS = REPO_ROOT / "tools"


class StagingAndCompatibilityTests(unittest.TestCase):
    def test_stage_gate_replays_committed_scenario_and_enforces_swap_and_reset_rules(self) -> None:
        proc = subprocess.run(
            [
                sys.executable,
                str(TOOLS / "stage"),
                "gate",
                "--root",
                str(REPO_ROOT),
                "--scenario",
                str(REPO_ROOT / "staging/synthetic-scenario.json"),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("stage: OK", proc.stdout)

    def test_check_compatibility_passes_on_repo_and_catches_tampered_immutable_fixture(self) -> None:
        ok = subprocess.run(
            [sys.executable, str(TOOLS / "check-compatibility"), "--root", str(REPO_ROOT)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)

        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            shutil.copytree(REPO_ROOT / "compatibility", tmp / "compatibility")
            # Tamper with an immutable baseline fixture -> SHA-256 mismatch MUST fail!
            cfg = tmp / "compatibility/v0.1.0/config.toml"
            cfg.write_text(cfg.read_text(encoding="utf-8") + "\n# tampered\n", encoding="utf-8")
            bad = subprocess.run(
                [sys.executable, str(TOOLS / "check-compatibility"), "--root", str(tmp)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn("SHA-256 mismatch", bad.stderr)


class OfflineReleasePackagingTests(unittest.TestCase):
    def test_reproducible_release_build_verify_and_tamper_or_host_leak_rejection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            repo = tmp / "repo"
            create_synthetic_repo(repo)
            for name in ("release-build", "verify-release", "check-compatibility", "stage"):
                dst = repo / "tools" / name
                shutil.copy2(TOOLS / name, dst)
                dst.chmod(0o755)
            shutil.copytree(REPO_ROOT / "compatibility", repo / "compatibility")
            shutil.copytree(REPO_ROOT / "staging", repo / "staging")
            _git(repo, "add", "-A")
            _git(repo, "commit", "-q", "-m", "add release tooling\n\nReview: 1 round — test")

            # 1. Refuses dirty working tree
            (repo / "dirty.txt").write_text("nope\n", encoding="utf-8")
            r_dirty = subprocess.run(
                [
                    sys.executable,
                    str(repo / "tools/release-build"),
                    "--repo",
                    str(repo),
                    "--output-dir",
                    str(tmp / "out-dirty"),
                    "--synthetic-artifact",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertNotEqual(r_dirty.returncode, 0)
            self.assertIn("dirty working tree", r_dirty.stderr)
            self.assertFalse((tmp / "out-dirty/release.json").exists())
            (repo / "dirty.txt").unlink()

            # 2. Two independent builds of the same commit produce byte-identical tar.gz & receipts!
            out1 = tmp / "rel-1"
            out2 = tmp / "rel-2"
            for out in (out1, out2):
                r = subprocess.run(
                    [
                        sys.executable,
                        str(repo / "tools/release-build"),
                        "--repo",
                        str(repo),
                        "--output-dir",
                        str(out),
                        "--synthetic-artifact",
                    ],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    close_fds=True,
                )
                self.assertEqual(r.returncode, 0, r.stderr)

            self.assertEqual(
                (out1 / "tze_hud-v0.1.0-linux.tar.gz").read_bytes(),
                (out2 / "tze_hud-v0.1.0-linux.tar.gz").read_bytes(),
            )
            self.assertEqual((out1 / "release.json").read_text(), (out2 / "release.json").read_text())

            # 3. Non-executing verify-release passes on clean release and evidence-pack carries observed fields.
            v_ok = subprocess.run(
                [sys.executable, str(TOOLS / "verify-release"), "--release-dir", str(out1)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(v_ok.returncode, 0, v_ok.stderr)
            ev_data = json.loads((out1 / "evidence-pack.json").read_text(encoding="utf-8"))
            rec_data = json.loads((out1 / "release.json").read_text(encoding="utf-8"))
            self.assertEqual(ev_data["tree_hash"], rec_data["tree_hash"])
            self.assertEqual(ev_data["source_revision"], rec_data["source_revision"])
            self.assertIsInstance(ev_data["restore_vs_rebuild"]["primary_restore"], dict)
            self.assertIsInstance(ev_data["restore_vs_rebuild"]["projection_rebuild"], dict)
            self.assertTrue(ev_data["restore_vs_rebuild"]["primary_restore"]["verified"])
            self.assertTrue(ev_data["conformance"]["compatibility_baselines"]["v0.1.0"]["verified"])
            self.assertTrue(ev_data["conformance"]["staging_replay"]["verified"])
            self.assertFalse(ev_data["conformance"]["gate_pass"]["verified"])

            # 3b. Mismatched evidence-pack source_revision, tree_hash, or malformed restore_vs_rebuild are rejected!
            for label, mutator, expected_msg in (
                ("source_revision", lambda d: d.__setitem__("source_revision", "0" * 40), "source_revision disagrees"),
                ("tree_hash", lambda d: d.__setitem__("tree_hash", "0" * 40), "tree_hash disagrees"),
                (
                    "restore_vs_rebuild",
                    lambda d: d.__setitem__("restore_vs_rebuild", {"primary_restore": {}, "projection_rebuild": {}}),
                    "boolean verified fields",
                ),
            ):
                bad_ev_dir = tmp / f"rel-bad-{label}"
                shutil.copytree(out1, bad_ev_dir)
                tampered_ev = json.loads((bad_ev_dir / "evidence-pack.json").read_text(encoding="utf-8"))
                mutator(tampered_ev)
                tampered_ev_bytes = (json.dumps(tampered_ev, indent=2, sort_keys=True) + "\n").encode("utf-8")
                (bad_ev_dir / "evidence-pack.json").write_bytes(tampered_ev_bytes)
                bad_rec = json.loads((bad_ev_dir / "release.json").read_text(encoding="utf-8"))
                bad_rec["outputs"]["evidence-pack.json"] = hashlib.sha256(tampered_ev_bytes).hexdigest()
                (bad_ev_dir / "release.json").write_text(json.dumps(bad_rec, indent=2), encoding="utf-8")
                v_bad_ev = subprocess.run(
                    [sys.executable, str(TOOLS / "verify-release"), "--release-dir", str(bad_ev_dir)],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    close_fds=True,
                )
                self.assertNotEqual(v_bad_ev.returncode, 0)
                self.assertIn(expected_msg, v_bad_ev.stderr)

            # 3c. After running tools/gate on the synthetic repo, release-build observes verified gate-pass!
            g_ok = subprocess.run(
                [sys.executable, str(repo / "tools/gate"), "--repo", str(repo)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(g_ok.returncode, 0, g_ok.stdout + g_ok.stderr)
            out_gated = tmp / "rel-gated"
            r_gated = subprocess.run(
                [
                    sys.executable,
                    str(repo / "tools/release-build"),
                    "--repo",
                    str(repo),
                    "--output-dir",
                    str(out_gated),
                    "--synthetic-artifact",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(r_gated.returncode, 0, r_gated.stderr)
            ev_gated = json.loads((out_gated / "evidence-pack.json").read_text(encoding="utf-8"))
            self.assertTrue(ev_gated["conformance"]["gate_pass"]["verified"])
            self.assertTrue(ev_gated["restore_vs_rebuild"]["projection_rebuild"]["verified"])
            self.assertGreaterEqual(ev_gated["conformance"]["gate_pass"]["suites"], 1)
            self.assertGreaterEqual(ev_gated["conformance"]["gate_pass"]["passed"], 1)
            v_gated = subprocess.run(
                [sys.executable, str(TOOLS / "verify-release"), "--release-dir", str(out_gated)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(v_gated.returncode, 0, v_gated.stderr)

            # 3d. Tampered compatibility baseline causes release-build to fail closed and write no release.json!
            (repo / "compatibility/v0.1.0/config.toml").write_text(
                (repo / "compatibility/v0.1.0/config.toml").read_text(encoding="utf-8") + "\n# tampered\n",
                encoding="utf-8",
            )
            _git(repo, "add", "compatibility/v0.1.0/config.toml")
            _git(repo, "commit", "-q", "-m", "tamper baseline\n\nReview: 1 round — test")
            out_bad_compat = tmp / "rel-bad-compat"
            r_bad_compat = subprocess.run(
                [
                    sys.executable,
                    str(repo / "tools/release-build"),
                    "--repo",
                    str(repo),
                    "--output-dir",
                    str(out_bad_compat),
                    "--synthetic-artifact",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertNotEqual(r_bad_compat.returncode, 0)
            self.assertIn("compatibility check failed", r_bad_compat.stderr)
            self.assertFalse((out_bad_compat / "release.json").exists())

            # 4. Tampered output artifact is caught by verify-release.
            (out1 / "tze_hud").write_bytes(b"tampered bytes\n")
            v_tamper = subprocess.run(
                [sys.executable, str(TOOLS / "verify-release"), "--release-dir", str(out1)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertNotEqual(v_tamper.returncode, 0)
            self.assertIn("digest mismatch", v_tamper.stderr)

            # 5. Host path leak inside output artifact is caught even when digest matches!
            leaked = b"binary with /home/alice/secret/src/main.rs embedded\n"
            (out2 / "tze_hud").write_bytes(leaked)
            rec = json.loads((out2 / "release.json").read_text(encoding="utf-8"))
            rec["outputs"]["tze_hud"] = hashlib.sha256(leaked).hexdigest()
            (out2 / "release.json").write_text(json.dumps(rec, indent=2), encoding="utf-8")
            v_leak = subprocess.run(
                [sys.executable, str(TOOLS / "verify-release"), "--release-dir", str(out2)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertNotEqual(v_leak.returncode, 0)
            self.assertIn("host path leaked", v_leak.stderr)


if __name__ == "__main__":
    unittest.main()
