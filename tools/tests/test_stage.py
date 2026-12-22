"""Focused unit and real headless runtime tests for tools/stage."""
# Spec: REQ-STAGE-001

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib
import unittest


REPO_ROOT = Path(__file__).resolve().parents[2]
TOOLS = REPO_ROOT / "tools"
STAGE_CLI = TOOLS / "stage"
SCENARIO = REPO_ROOT / "staging/synthetic-scenario.json"
STAGE_CONFIG = REPO_ROOT / "staging/config.toml"
COMPAT_AGENTS = REPO_ROOT / "compatibility/v0.1.0/agents.toml"


def _run_stage(
    args: list[str],
    *,
    env: dict[str, str] | None = None,
    cwd: Path = REPO_ROOT,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(STAGE_CLI), *args],
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        close_fds=True,
    )


def _ensure_headless_stage_binary() -> tuple[Path, Path | None]:
    """Locate prebuilt `headless_stage`, or build into an isolated target dir.

    Returns `(binary_path, temp_target_dir_to_cleanup)`.
    """
    exe = "headless_stage.exe" if os.name == "nt" else "headless_stage"
    env_bin = os.environ.get("TZE_STAGE_BINARY")
    if env_bin:
        resolved = Path(env_bin).resolve()
        if not resolved.is_file() or not os.access(resolved, os.X_OK):
            raise RuntimeError(f"TZE_STAGE_BINARY is not executable: {resolved}")
        return resolved, None

    candidates: list[Path] = []
    cargo_target = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target:
        td = Path(cargo_target)
        candidates.extend(
            [
                td / "debug" / "examples" / exe,
                td / "workspace" / "debug" / "examples" / exe,
                td / "release" / "examples" / exe,
                td / "workspace" / "release" / "examples" / exe,
            ]
        )
    candidates.extend(
        [
            REPO_ROOT / "target" / "debug" / "examples" / exe,
            REPO_ROOT / "target" / "release" / "examples" / exe,
        ]
    )
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand.resolve(), None

    # Inside tools/gate Phase 3 (--no-build), Phase 1 already populated CARGO_TARGET_DIR;
    # fail fast rather than invoking Cargo during --no-build.
    if cargo_target and (Path(cargo_target) / "rust-workspace.json").is_file():
        raise RuntimeError(
            f"prebuilt headless_stage binary missing under gate target {cargo_target}"
        )

    # Standalone run without a prebuilt binary: compile into a private target dir so
    # this test never races with concurrent rust-workspace builds in tools/run-tests.
    private_target = Path(tempfile.mkdtemp(prefix="tze-stage-test-target-"))
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(private_target)
    env.setdefault("CARGO_INCREMENTAL", "0")
    proc = subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--offline",
            "-p",
            "tze_hud_runtime",
            "--example",
            "headless_stage",
        ],
        cwd=str(REPO_ROOT),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        close_fds=True,
    )
    if proc.returncode != 0:
        shutil.rmtree(private_target, ignore_errors=True)
        raise RuntimeError(f"failed to build headless_stage offline:\n{proc.stderr[-2000:]}")
    built = private_target / "debug" / "examples" / exe
    if not built.is_file():
        shutil.rmtree(private_target, ignore_errors=True)
        raise RuntimeError(f"built headless_stage missing at {built}")
    return built.resolve(), private_target


class StageLifecycleAndContractTests(unittest.TestCase):
    def test_create_swap_reset_and_snapshot_integrity(self) -> None:
        with tempfile.TemporaryDirectory(prefix="test-stage-life-") as tmp_str:
            tmp = Path(tmp_str)
            env_dir = tmp / "env"

            # 1. Create with generated ephemeral agent: raw PSK stays outside agents.toml & instance.json.
            r_create = _run_stage(
                [
                    "create",
                    "--env-dir",
                    str(env_dir),
                    "--name",
                    "dev-a",
                    "--tier",
                    "dev",
                    "--config",
                    str(STAGE_CONFIG),
                    "--generate-agent",
                    "--contract-version",
                    "v0.1.0",
                ]
            )
            self.assertEqual(r_create.returncode, 0, r_create.stderr)
            meta = json.loads(r_create.stdout)
            state_dir = Path(meta["state_dir"])
            self.assertTrue((state_dir / "tze_hud.toml").is_file())
            self.assertTrue((state_dir / "config.toml").is_file())
            self.assertTrue((state_dir / "agents.toml").is_file())

            creds_path = state_dir / ".ephemeral-credentials.json"
            if os.name == "posix":
                self.assertEqual(stat.S_IMODE(creds_path.stat().st_mode), 0o600)
            creds = json.loads(creds_path.read_text(encoding="utf-8"))
            raw_psk = creds["psk"]
            agents_text = (state_dir / "agents.toml").read_text(encoding="utf-8")
            self.assertNotIn(raw_psk, agents_text)
            self.assertNotIn(raw_psk, r_create.stdout)
            expected_digest = hashlib.sha256(raw_psk.encode("utf-8")).hexdigest()
            parsed_agents = tomllib.loads(agents_text)
            self.assertEqual(
                parsed_agents["agents"]["stage-admin"]["psk_sha256"],
                expected_digest,
            )

            # Duplicate create fails closed.
            r_dup = _run_stage(
                [
                    "create",
                    "--env-dir",
                    str(env_dir),
                    "--name",
                    "dev-a",
                    "--tier",
                    "dev",
                    "--config",
                    str(STAGE_CONFIG),
                ]
            )
            self.assertNotEqual(r_dup.returncode, 0)

            # 2. Compatible minor swap preserves lineage; incompatible major swap fails without mutation.
            r_swap_ok = _run_stage(
                [
                    "swap",
                    "--env-dir",
                    str(env_dir),
                    "--name",
                    "dev-a",
                    "--binary",
                    "synthetic-v012",
                    "--contract-version",
                    "v0.1.2",
                ]
            )
            self.assertEqual(r_swap_ok.returncode, 0, r_swap_ok.stderr)
            swapped = json.loads(r_swap_ok.stdout)
            self.assertEqual(swapped["lineage_id"], meta["lineage_id"])
            self.assertEqual(swapped["contract_version"], "v0.1.2")

            r_swap_bad = _run_stage(
                [
                    "swap",
                    "--env-dir",
                    str(env_dir),
                    "--name",
                    "dev-a",
                    "--binary",
                    "synthetic-v200",
                    "--contract-version",
                    "v2.0.0",
                ]
            )
            self.assertNotEqual(r_swap_bad.returncode, 0)
            after_bad_swap = json.loads((env_dir / "dev-a/instance.json").read_text(encoding="utf-8"))
            self.assertEqual(after_bad_swap["contract_version"], "v0.1.2")

            # 3. Immutable snapshot reset: prod -> dev mints new lineage_id; tamper/mutable/upward/traversal fail.
            snap_dir = tmp / "snap-prod"
            snap_dir.mkdir()
            shutil.copy2(STAGE_CONFIG, snap_dir / "config.toml")
            shutil.copy2(COMPAT_AGENTS, snap_dir / "agents.toml")
            snap_meta = {
                "schema": 1,
                "snapshot_id": "snap-prod-001",
                "tier": "prod",
                "immutable": True,
                "files": {
                    "config.toml": hashlib.sha256((snap_dir / "config.toml").read_bytes()).hexdigest(),
                    "agents.toml": hashlib.sha256((snap_dir / "agents.toml").read_bytes()).hexdigest(),
                },
            }
            (snap_dir / "snapshot.json").write_text(json.dumps(snap_meta), encoding="utf-8")

            r_reset = _run_stage(
                ["reset", "--env-dir", str(env_dir), "--name", "dev-a", "--snapshot", str(snap_dir)]
            )
            self.assertEqual(r_reset.returncode, 0, r_reset.stderr)
            reset_meta = json.loads(r_reset.stdout)
            self.assertNotEqual(reset_meta["lineage_id"], meta["lineage_id"])
            self.assertTrue((state_dir / "tze_hud.toml").is_file())
            self.assertFalse((state_dir / ".ephemeral-credentials.json").exists())

            # Tampered snapshot fails closed and preserves existing state.
            (snap_dir / "config.toml").write_text("# tampered\n", encoding="utf-8")
            r_tamper = _run_stage(
                ["reset", "--env-dir", str(env_dir), "--name", "dev-a", "--snapshot", str(snap_dir)]
            )
            self.assertNotEqual(r_tamper.returncode, 0)
            self.assertIn("snapshot integrity failure", r_tamper.stderr)
            self.assertEqual(
                hashlib.sha256((state_dir / "config.toml").read_bytes()).hexdigest(),
                reset_meta["config_sha256"],
            )

            # Mutable snapshot fails closed.
            snap_mut = tmp / "snap-mut"
            snap_mut.mkdir()
            shutil.copy2(STAGE_CONFIG, snap_mut / "config.toml")
            (snap_mut / "snapshot.json").write_text(
                json.dumps(
                    {
                        "schema": 1,
                        "snapshot_id": "snap-mut",
                        "tier": "prod",
                        "immutable": False,
                        "files": {
                            "config.toml": hashlib.sha256(
                                (snap_mut / "config.toml").read_bytes()
                            ).hexdigest()
                        },
                    }
                ),
                encoding="utf-8",
            )
            r_mut = _run_stage(
                ["reset", "--env-dir", str(env_dir), "--name", "dev-a", "--snapshot", str(snap_mut)]
            )
            self.assertNotEqual(r_mut.returncode, 0)
            self.assertIn("immutable=true", r_mut.stderr)

            # Path traversal filename fails closed.
            snap_trav = tmp / "snap-trav"
            snap_trav.mkdir()
            shutil.copy2(STAGE_CONFIG, snap_trav / "config.toml")
            (snap_trav / "snapshot.json").write_text(
                json.dumps(
                    {
                        "schema": 1,
                        "snapshot_id": "snap-trav",
                        "tier": "prod",
                        "immutable": True,
                        "files": {
                            "config.toml": hashlib.sha256(
                                (snap_trav / "config.toml").read_bytes()
                            ).hexdigest(),
                            "../escape.toml": "0" * 64,
                        },
                    }
                ),
                encoding="utf-8",
            )
            r_trav = _run_stage(
                ["reset", "--env-dir", str(env_dir), "--name", "dev-a", "--snapshot", str(snap_trav)]
            )
            self.assertNotEqual(r_trav.returncode, 0)
            self.assertIn("unsafe snapshot filename", r_trav.stderr)

            # Path-traversal instance names fail closed on create/swap/reset.
            for bad_name in ("../escape", "nested/name", ".."):
                r_bad_create = _run_stage(
                    [
                        "create",
                        "--env-dir",
                        str(env_dir),
                        "--name",
                        bad_name,
                        "--tier",
                        "dev",
                        "--config",
                        str(STAGE_CONFIG),
                    ]
                )
                self.assertNotEqual(r_bad_create.returncode, 0, bad_name)
                self.assertIn("invalid instance name", r_bad_create.stderr)

                r_bad_swap = _run_stage(
                    [
                        "swap",
                        "--env-dir",
                        str(env_dir),
                        "--name",
                        bad_name,
                        "--binary",
                        "synthetic-v012",
                        "--contract-version",
                        "v0.1.2",
                    ]
                )
                self.assertNotEqual(r_bad_swap.returncode, 0, bad_name)

                r_bad_reset = _run_stage(
                    [
                        "reset",
                        "--env-dir",
                        str(env_dir),
                        "--name",
                        bad_name,
                        "--snapshot",
                        str(snap_dir),
                    ]
                )
                self.assertNotEqual(r_bad_reset.returncode, 0, bad_name)

    def test_open_check_record_and_runtime_mode_enforcement(self) -> None:
        with tempfile.TemporaryDirectory(prefix="test-stage-modes-") as tmp_str:
            tmp = Path(tmp_str)
            env_dir = tmp / "opened-env"
            receipt_out = tmp / "receipt.json"

            # open -> check -> record reuse the same env_dir cleanly in synthetic mode.
            r_open = _run_stage(
                [
                    "open",
                    "--root",
                    str(REPO_ROOT),
                    "--scenario",
                    str(SCENARIO),
                    "--env-dir",
                    str(env_dir),
                ]
            )
            self.assertEqual(r_open.returncode, 0, r_open.stderr)

            r_check = _run_stage(
                [
                    "check",
                    "--root",
                    str(REPO_ROOT),
                    "--scenario",
                    str(SCENARIO),
                    "--env-dir",
                    str(env_dir),
                    "--runtime",
                    "synthetic",
                ]
            )
            self.assertEqual(r_check.returncode, 0, r_check.stderr)
            checked = json.loads(r_check.stdout)
            self.assertEqual(checked["runtime_mode"], "synthetic")

            r_rec = _run_stage(
                [
                    "record",
                    "--root",
                    str(REPO_ROOT),
                    "--scenario",
                    str(SCENARIO),
                    "--env-dir",
                    str(env_dir),
                    "--output",
                    str(receipt_out),
                    "--runtime",
                    "synthetic",
                ]
            )
            self.assertEqual(r_rec.returncode, 0, r_rec.stderr)
            self.assertTrue(receipt_out.is_file())
            self.assertEqual(json.loads(receipt_out.read_text(encoding="utf-8"))["runtime_mode"], "synthetic")

            # --runtime real without a binary MUST fail closed (never silently downgrade to synthetic).
            isolated_root = tmp / "no-target-root"
            shutil.copytree(REPO_ROOT / "staging", isolated_root / "staging")
            shutil.copytree(REPO_ROOT / "compatibility", isolated_root / "compatibility")
            clean_env = {
                k: v
                for k, v in os.environ.items()
                if k not in ("CARGO_TARGET_DIR", "TZE_STAGE_BINARY")
            }
            r_real_missing = _run_stage(
                [
                    "gate",
                    "--root",
                    str(isolated_root),
                    "--scenario",
                    str(isolated_root / "staging/synthetic-scenario.json"),
                    "--runtime",
                    "real",
                ],
                env=clean_env,
                cwd=isolated_root,
            )
            self.assertNotEqual(r_real_missing.returncode, 0)
            self.assertIn("not found", r_real_missing.stderr)

            # Explicit nonexistent --binary fails closed even under --runtime auto.
            r_bad_bin = _run_stage(
                [
                    "gate",
                    "--root",
                    str(REPO_ROOT),
                    "--scenario",
                    str(SCENARIO),
                    "--binary",
                    str(tmp / "does-not-exist"),
                ]
            )
            self.assertNotEqual(r_bad_bin.returncode, 0)
            self.assertIn("not executable", r_bad_bin.stderr)

            # Scenario paths escaping root directory fail closed.
            esc_scenario = tmp / "escape-scenario.json"
            esc_data = json.loads(SCENARIO.read_text(encoding="utf-8"))
            esc_data["config_path"] = "../../etc/passwd"
            esc_scenario.write_text(json.dumps(esc_data), encoding="utf-8")
            r_esc = _run_stage(
                [
                    "gate",
                    "--root",
                    str(isolated_root),
                    "--scenario",
                    str(esc_scenario),
                    "--runtime",
                    "synthetic",
                ]
            )
            self.assertNotEqual(r_esc.returncode, 0)
            self.assertIn("escapes root directory", r_esc.stderr)


class RealHeadlessStagingTests(unittest.TestCase):
    binary: Path
    _temp_target: Path | None = None

    @classmethod
    def setUpClass(cls) -> None:
        cls.binary, cls._temp_target = _ensure_headless_stage_binary()

    @classmethod
    def tearDownClass(cls) -> None:
        if cls._temp_target is not None:
            shutil.rmtree(cls._temp_target, ignore_errors=True)

    def test_real_headless_runtime_full_scenario_and_capabilities(self) -> None:
        with tempfile.TemporaryDirectory(prefix="test-stage-real-") as tmp_str:
            tmp = Path(tmp_str)
            receipt_out = tmp / "real-receipt.json"
            proc = _run_stage(
                [
                    "record",
                    "--root",
                    str(REPO_ROOT),
                    "--scenario",
                    str(SCENARIO),
                    "--output",
                    str(receipt_out),
                    "--runtime",
                    "real",
                    "--binary",
                    str(self.binary),
                ]
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            receipt = json.loads(receipt_out.read_text(encoding="utf-8"))
            self.assertEqual(receipt["runtime_mode"], "real")
            self.assertEqual(receipt["operations_verified"], 5)
            self.assertEqual(receipt["runtime_checks_verified"], 11)

            steps = {item["step"]: item for item in receipt["runtime_outcomes"]}
            expected_steps = {
                "runtime_boot",
                "admin_status",
                "config_themes",
                "mcp_initialize",
                "mcp_tools_list",
                "mcp_surfaces",
                "zones_notification",
                "widgets_dock",
                "portal_transcript",
                "owner_safe_mode",
                "runtime_shutdown",
            }
            self.assertEqual(set(steps.keys()), expected_steps)
            for name, item in steps.items():
                self.assertEqual(item["mode"], "real", name)
                self.assertTrue(item["ok"], name)
            self.assertGreater(steps["runtime_boot"]["token_count"], 0)
            self.assertEqual(steps["runtime_shutdown"]["exit_code"], 0)

    def test_real_headless_runtime_failure_isolation_and_clean_teardown(self) -> None:
        with tempfile.TemporaryDirectory(prefix="test-stage-fail-") as tmp_str:
            tmp = Path(tmp_str)
            sandbox_root = tmp / "root"
            shutil.copytree(REPO_ROOT / "staging", sandbox_root / "staging")
            shutil.copytree(REPO_ROOT / "compatibility", sandbox_root / "compatibility")

            # 1. Mid-scenario assertion failure must fail non-zero and leave zero orphan headless_stage processes.
            sc_path = sandbox_root / "staging/synthetic-scenario.json"
            sc = json.loads(sc_path.read_text(encoding="utf-8"))
            for chk in sc["runtime_checks"]:
                if chk["step"] == "config_themes":
                    chk["expect_tokens"]["shape.m"] = "999"
            sc_path.write_text(json.dumps(sc, indent=2), encoding="utf-8")

            env_dir = tmp / "fail-env"
            proc = _run_stage(
                [
                    "check",
                    "--root",
                    str(sandbox_root),
                    "--scenario",
                    str(sc_path),
                    "--env-dir",
                    str(env_dir),
                    "--runtime",
                    "real",
                    "--binary",
                    str(self.binary),
                ]
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("design token 'shape.m' mismatch", proc.stderr)

            # Verify no headless_stage child bound to this temp dir survived teardown.
            if Path("/proc").is_dir():
                marker = str(env_dir)
                leaked = []
                for entry in Path("/proc").iterdir():
                    if not entry.name.isdigit():
                        continue
                    try:
                        cmdline = (entry / "cmdline").read_bytes().decode("utf-8", "replace")
                    except OSError:
                        continue
                    if "headless_stage" in cmdline and marker in cmdline:
                        leaked.append((entry.name, cmdline))
                self.assertEqual(leaked, [], f"leaked headless_stage process(es): {leaked}")

            # 2. Invalid config rejected by real tze_hud_config validator fails closed at boot.
            bad_cfg = sandbox_root / "staging/config.toml"
            bad_cfg.write_text(
                '[runtime]\nprofile = "full-display"\n\n[zones.custom_illegal]\n\n[[tabs]]\nname = "Main"\n',
                encoding="utf-8",
            )
            sc = json.loads(SCENARIO.read_text(encoding="utf-8"))
            sc_path.write_text(json.dumps(sc, indent=2), encoding="utf-8")
            proc_bad_cfg = _run_stage(
                [
                    "gate",
                    "--root",
                    str(sandbox_root),
                    "--scenario",
                    str(sc_path),
                    "--runtime",
                    "real",
                    "--binary",
                    str(self.binary),
                ]
            )
            self.assertNotEqual(proc_bad_cfg.returncode, 0)
            self.assertIn("invalid config", proc_bad_cfg.stderr)


if __name__ == "__main__":
    unittest.main()
