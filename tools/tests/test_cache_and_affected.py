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
    _payload_digest,
    cargo_home_slot,
    compute_dep_cache_key,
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

    def test_invalid_base_is_not_an_empty_plan(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_synthetic_repo(root)
            proc = subprocess.run(
                [sys.executable, str(AFFECTED), "--root", tmp, "--print-only", "missing-rev"],
                capture_output=True, text=True,
            )
            self.assertNotEqual(proc.returncode, 0, proc.stdout)
            self.assertIn("base", proc.stderr)

    def test_git_tracks_both_sides_of_moves_and_local_edits(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_synthetic_repo(root)
            names = ["src", "dest", "local", "new", "staged", "unrelated"]
            packages = []
            for name in names:
                folder = root / name
                folder.mkdir()
                packages.append({"name": name, "manifest_path": str(folder / "Cargo.toml")})
                (folder / "lib.rs").write_text(f"// {name}\n")
            (root / "meta.json").write_text(json.dumps({"packages": packages}))
            _git(root, "add", "-A")
            _git(root, "commit", "-qm", "workspace")
            _git(root, "mv", "src/lib.rs", "dest/moved.rs")
            _git(root, "commit", "-qm", "move")
            (root / "local/lib.rs").write_text("// unstaged")
            (root / "staged/lib.rs").write_text("// staged")
            _git(root, "add", "staged")
            (root / "new/odd\nname.rs").write_text("// untracked")
            result = subprocess.check_output(
                [sys.executable, str(AFFECTED), "--root", tmp, "--print-only", "HEAD~1",
                 "--metadata-json", str(root / "meta.json")],
            )
            self.assertEqual(json.loads(result)["rust_packages"], sorted(names[:-1]))

    def test_shared_fixtures_select_their_actual_consumers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            names = ["tze_hud_mcp", "benchmark", "integration", "render_artifacts", "poc_demo", "other"]
            meta = {"packages": [{"name": name, "manifest_path": str(root / name / "Cargo.toml")}
                                 for name in names]}
            api = self._run_plan(root, meta, ["docs/api.md"])
            self.assertEqual(api["rust_packages"], ["tze_hud_mcp"])
            self.assertIn("doc-guards", api["python_suites"])
            mixed = self._run_plan(root, meta, ["tools/run-tests", "docs/api.md"])
            self.assertIn("doc-guards", mixed["python_suites"])
            smoke = self._run_plan(root, meta, ["scripts/ci/windows_smoke.py"])
            self.assertIn("python-scripts-tests", smoke["python_suites"])
            config = self._run_plan(root, meta, ["app/tze_hud_app/config/production.toml"])
            self.assertIn("python-scripts-tests", config["python_suites"])
            render = {"packages": [{"name": "render_artifacts",
                                    "manifest_path": str(root / "examples/render_artifacts/Cargo.toml")}]}
            build = self._run_plan(root, render, ["examples/render_artifacts/build.rs"])
            self.assertEqual(build["python_suites"], ["python-tools"])
            skill = self._run_plan(root, meta, [".claude/skills/hud-projection/SKILL.md"])
            self.assertEqual(skill["rust_packages"], ["benchmark", "tze_hud_mcp"])
            self.assertIn("python-scripts-ci", skill["python_suites"])
            self.assertIn("python-user-test", skill["python_suites"])
            perf = self._run_plan(root, meta, [".claude/skills/user-test-performance/scripts/widget_soak_runner.py"])
            self.assertIn("python-user-test-performance", perf["python_suites"])
            self.assertEqual(perf["rust_packages"], [])

    def test_selected_unittest_cannot_silently_skip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_synthetic_repo(root)
            test = root / "scripts/ci/test_skip.py"
            test.parent.mkdir(parents=True)
            test.write_text("import unittest\nclass T(unittest.TestCase):\n    def test_skip(self): self.skipTest('hidden')\n")
            result = subprocess.run(
                [sys.executable, str(AFFECTED), "--root", tmp, "HEAD", "--jobs", "1"],
                capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("python-scripts-ci", result.stdout, result.stderr)
            self.assertIn("1 skipped", result.stdout)
            self.assertNotIn("python-tests", result.stdout)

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

    def test_affected_tests_cross_package_inputs_are_mechanically_verified(self) -> None:
        """Mechanically check TEST_INPUTS, literal path checks, and cross-package Rust reads."""
        import importlib.machinery
        import importlib.util
        import re

        src_path = REPO_ROOT / "tools/affected-tests"
        loader = importlib.machinery.SourceFileLoader("affected_tests_mod", str(src_path))
        spec = importlib.util.spec_from_loader("affected_tests_mod", loader)
        assert spec is not None and spec.loader is not None
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        meta_proc = subprocess.run(
            ["cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version", "1"],
            cwd=str(REPO_ROOT),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )
        self.assertEqual(meta_proc.returncode, 0, meta_proc.stderr)
        metadata = json.loads(meta_proc.stdout)
        ws_pkgs = {p["name"] for p in metadata["packages"]}

        # 1. Every TEST_INPUTS pattern must match at least one real file and reference real workspace packages.
        for pattern, packages in mod.TEST_INPUTS.items():
            matched = list(REPO_ROOT.glob(pattern))
            self.assertTrue(matched, f"TEST_INPUTS pattern matches no repo files: {pattern}")
            for pkg in packages:
                self.assertIn(pkg, ws_pkgs, f"TEST_INPUTS names unknown workspace package: {pkg}")

        # 2. Every hardcoded literal path in `if rel == "..."` / `elif rel == "..."` must exist in the repo.
        src_text = src_path.read_text(encoding="utf-8")
        for m in re.finditer(r'\b(?:if|elif)\s+rel\s*==\s*"([^"]+)"', src_text):
            lit_path = REPO_ROOT / m.group(1)
            self.assertTrue(lit_path.exists(), f"stale literal path in tools/affected-tests: {m.group(1)}")

        # 3. Every cross-package include_str!/include_bytes! or concat!(env!("CARGO_MANIFEST_DIR"), "...")
        #    in Rust sources must be covered by compute_affected.
        pkg_roots: list[tuple[Path, str]] = []
        for p in metadata["packages"]:
            pkg_roots.append((Path(p["manifest_path"]).resolve().parent, p["name"]))
        pkg_roots.sort(key=lambda pair: len(pair[0].as_posix()), reverse=True)

        include_re = re.compile(r'include_(?:str|bytes)!\s*\(\s*"(\.\.[^"]+)"\s*,?\s*\)')
        manifest_concat_re = re.compile(
            r'concat!\s*\(\s*env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*"(/\.\.[^"]+)"\s*,?\s*\)'
        )
        missing_coverage: list[str] = []
        for top in ("crates", "app", "examples", "tests"):
            base = REPO_ROOT / top
            if not base.is_dir():
                continue
            for rs in sorted(base.rglob("*.rs")):
                rs_resolved = rs.resolve()
                owner = next((name for pdir, name in pkg_roots if rs_resolved.is_relative_to(pdir)), None)
                if owner is None:
                    continue
                owner_dir = next(pdir for pdir, name in pkg_roots if name == owner)
                text = rs.read_text(encoding="utf-8", errors="replace")
                candidates: list[Path] = []
                for m in include_re.finditer(text):
                    candidates.append((rs_resolved.parent / m.group(1)).resolve())
                for m in manifest_concat_re.finditer(text):
                    candidates.append((owner_dir / m.group(1).lstrip("/")).resolve())
                for target in candidates:
                    if not target.is_file() or not target.is_relative_to(REPO_ROOT.resolve()):
                        continue
                    if target.is_relative_to(owner_dir):
                        continue
                    target_rel = target.relative_to(REPO_ROOT.resolve()).as_posix()
                    plan = mod.compute_affected([target_rel], metadata, REPO_ROOT)
                    if not plan["whole_workspace"] and owner not in plan["rust_packages"]:
                        missing_coverage.append(
                            f"{rs.relative_to(REPO_ROOT).as_posix()} reads {target_rel} (owner={owner} not selected)"
                        )
        self.assertEqual(
            missing_coverage,
            [],
            "uncovered cross-package Rust file reads:\n" + "\n".join(missing_coverage),
        )


class CargoRevisionTests(unittest.TestCase):
    def test_worker_build_tracks_own_commits_packed_branch_and_detached_head(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            main, worker = root / "main", root / "linked checkout"
            create_synthetic_repo(main)
            example = Path("examples/render_artifacts")
            config = Path("app/tze_hud_app/config/production.toml")
            for rel in (example / "build.rs", Path("tools/cargo_revision.rs")):
                (main / rel).parent.mkdir(parents=True, exist_ok=True)
                (main / rel).write_bytes((REPO_ROOT / rel).read_bytes())
            for rel in (config, Path("crates/demo"), Path("assets/demo")):
                (main / rel).parent.mkdir(parents=True, exist_ok=True)
                (main / rel).write_text("")
            (main / "Cargo.toml").write_text('[workspace]\nmembers=["examples/render_artifacts"]\n')
            (main / "Cargo.lock").write_text('version = 4\n[[package]]\nname="probe"\nversion="0.1.0"\n')
            (main / example / "Cargo.toml").write_text(
                '[package]\nname="probe"\nversion="0.1.0"\nedition="2024"\n[lib]\npath="lib.rs"\n'
            )
            (main / example / "lib.rs").write_text('pub const REV: &str = env!("RENDER_SCENE_BUILD_HEAD");\n')
            _git(main, "add", "-A")
            _git(main, "commit", "-qm", "renderer inputs")
            _git(main, "worktree", "add", "-b", "worker", str(worker))
            # Simulate Cargo invoked by a hook in the other checkout.
            env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
            env.update(CARGO_HOME=str(root / "cargo"), CARGO_TARGET_DIR=str(root / "target"),
                       CARGO_BUILD_JOBS="1", GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
                       GIT_DIR=str(main / ".git"), GIT_WORK_TREE=str(main))

            def check(fresh: bool, dirty: str = "false") -> None:
                result = subprocess.run(
                    ["cargo", "check", "--locked", "--offline", "--manifest-path", str(worker / "Cargo.toml"),
                     "--message-format=json"], cwd=REPO_ROOT, env=env, capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                events = [json.loads(line) for line in result.stdout.splitlines()]
                [build] = [dict(e["env"]) for e in events if e["reason"] == "build-script-executed"]
                self.assertEqual(build["RENDER_SCENE_BUILD_HEAD"], _git(worker, "rev-parse", "HEAD").stdout.strip())
                self.assertEqual(build["RENDER_SCENE_BUILD_DIRTY"], dirty)
                self.assertEqual([e["fresh"] for e in events if e.get("target", {}).get("name") == "probe"
                                  and e["reason"] == "compiler-artifact"], [fresh])

            check(False)
            _git(main, "commit", "--allow-empty", "-qm", "unrelated agent")
            check(True)
            _git(worker, "commit", "--allow-empty", "-qm", "own edit")
            check(False)
            _git(main, "pack-refs", "--all")
            check(False)
            check(True)
            # Move refs in this private fixture without a checkout. A changed
            # index would mask a missing packed-to-loose or HEAD watcher.
            _git(worker, "update-ref", "refs/heads/worker", "main")
            check(False)
            _git(worker, "update-ref", "--no-deref", "HEAD", "HEAD~1")
            check(False)
            check(True)
            (worker / config).write_text("[runtime]\n")
            check(False, "true")


class DepCacheAndStagedBuilderTests(unittest.TestCase):
    def test_phase_one_reuses_only_registry_artifacts_across_disposable_builds(self) -> None:
        # A copied cache payload can still yield a fully cold build. Observe Cargo's
        # actual freshness verdict using the same offline store and pinned tools.
        import tomllib
        from _common import (
            build_curated_host_tools, discover_offline_stores, prepare_readonly_cargo_home,
            read_toolchain_spec,
        )

        stores = discover_offline_stores(REPO_ROOT, os.environ, require_python_deps=False, require_lvp=False)
        lock = tomllib.loads((REPO_ROOT / "Cargo.lock").read_text())
        version = next(p["version"] for p in lock["package"] if p["name"] == "unicode-ident")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cache = root / "cache"
            manifest = json.loads((REPO_ROOT / "tools/host-tools.json").read_text())
            tools = [t for t in manifest["required"] if t["name"] in ("cargo", "rustc")]
            (root / "tools.json").write_text(json.dumps({"required": tools}))
            build_curated_host_tools(
                root / "tools.json", root / "bin", toolchain_channel=read_toolchain_spec(REPO_ROOT)[0],
                caller_env=os.environ,
            )
            for i in range(2):
                job = root / str(i)
                src, target = job / "src", job / "target"
                (src / "src").mkdir(parents=True)
                (src / "Cargo.toml").write_text(
                    '[workspace]\nexclude=["local"]\n[package]\nname="demo"\nversion="0.1.0"\nedition="2024"\n'
                    f'[dependencies]\nunicode-ident="={version}"\nlocal={{path="local"}}\n'
                )
                (src / "local/src").mkdir(parents=True)
                (src / "local/Cargo.toml").write_text('[package]\nname="local"\nversion="0.1.0"\nedition="2024"\n')
                (src / "local/src/lib.rs").write_text(f"pub const VALUE: i32 = {i};\n")
                (src / "src/lib.rs").write_text("pub use local::VALUE;\n")
                home = prepare_readonly_cargo_home(stores.cargo_home, job / "cargo-home")
                with cargo_home_slot(cache, home) as slot:
                    self.assertIsNotNone(slot)
                    alias = slot.path
                    env = {"PATH": str(root / "bin"), "HOME": str(job), "CARGO_HOME": str(alias),
                           "CARGO_TARGET_DIR": str(target)}
                    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=src, env=env,
                                   check=True, capture_output=True)
                    key = compute_dep_cache_key(src, host_digest="fixture", profile_kind="tests")
                    self.assertEqual(try_restore_dep_cache(cache, key, target), bool(i))
                    self.assertFalse(list((target / "debug/deps").glob("liblocal-*.rlib")))
                    result = subprocess.run(
                        ["cargo", "build", "--locked", "--offline", "--message-format=json"],
                        cwd=src, env=env, capture_output=True, text=True,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    artifacts = [json.loads(line) for line in result.stdout.splitlines()]
                    fresh = {a["target"]["name"]: a["fresh"] for a in artifacts if a["reason"] == "compiler-artifact"}
                    self.assertEqual(fresh, {"unicode_ident": bool(i), "demo": False, "local": False})
                    if not i:
                        self.assertTrue(try_publish_dep_cache(cache, key, target, export_dir=src, env=env))

    def test_warm_workspace_uses_its_own_binaries_and_no_dev_features_leak(self) -> None:
        import runpy
        from _common import read_toolchain_spec

        gate = runpy.run_path(str(REPO_ROOT / "tools/gate"))
        run = runpy.run_path(str(REPO_ROOT / "tools/run-tests"))["_run_nextest_suite"]
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            root, cache, target = base / "src", base / "cache", base / "target"
            root.mkdir()
            (root / "Cargo.toml").write_text(
                '[workspace]\nresolver="2"\nmembers=["runtime","tests/integration","examples/benchmark"]\n'
            )

            def crate(path, name, features, file, code):
                dest = root / path
                (dest / file).parent.mkdir(parents=True)
                (dest / "Cargo.toml").write_text(
                    f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2024"\n{features}\n'
                )
                (dest / file).write_text(code)

            dependency = '[dependencies]\ntze_hud_runtime={path="../../runtime"}'
            crate("runtime", "tze_hud_runtime", "[features]\ndev-mode=[]", "src/lib.rs",
                  'pub const DEV: bool = cfg!(feature="dev-mode");\n#[test] fn workspace() { assert!(DEV); }')
            crate("tests/integration", "integration", dependency, "tests/it.rs",
                  "#[test] fn separate() { assert!(!tze_hud_runtime::DEV); }")
            crate("examples/benchmark", "benchmark", "[features]\nheadless=[]\n" + dependency,
                  "src/bin/token_footprint_calibration.rs",
                  'fn main() { assert!(cfg!(feature="headless") && !tze_hud_runtime::DEV); }\n'
                  '#[test] fn headless() { assert!(cfg!(feature="headless") && tze_hud_runtime::DEV); }')

            env = {
                "PATH": os.environ["PATH"], "HOME": tmp, "CARGO_HOME": str(base / "cargo"),
                "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
                "RUSTUP_TOOLCHAIN": read_toolchain_spec(REPO_ROOT)[0], "CARGO_TARGET_DIR": str(target),
            }
            subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, env=env, check=True)
            entry = cache / "dep-cache" / "warm"
            (entry / "target/debug").mkdir(parents=True)
            (entry / ".manifest.json").write_text(json.dumps({
                "schema": 2, "key": "warm", "payload_sha256": _payload_digest(entry / "target"),
            }))
            self.assertTrue(try_restore_dep_cache(cache, "warm", target))

            def plan(jobs=9, key="warm", space=10 << 30):
                return gate["_test_builds"](root, env, target, jobs, cache, key, space)

            for options in (dict(jobs=1), dict(key=None), dict(key="missing"), dict(space=0)):
                single = plan(**options)
                self.assertEqual(len(single), 1)
                self.assertEqual(single[0][3]["CARGO_BUILD_JOBS"], str(options.get("jobs", 9)))
                self.assertFalse((target / "workspace").exists())
            tasks = plan()
            self.assertEqual(len(tasks), 2)
            self.assertEqual([int(task[3]["CARGO_BUILD_JOBS"]) for task in tasks], [9, 3])
            # The fixture owns one suite worker. Exercise both real command
            # lines within that slot after checking their production budgets.
            for task in tasks:
                task[3]["CARGO_BUILD_JOBS"] = "1"
            for name, rc, output, _ in gate["_run_parallel"](tasks, jobs=1):
                self.assertEqual(rc, 0, f"{name}: {output}")
            for name, count in [("rust-workspace", 2), ("rust-integration", 1)]:
                metadata = json.loads((target / f"{name}.json").read_text())
                self.assertEqual(Path(metadata["rust-build-meta"]["target-directory"]), target / "workspace")
                result = run(name, root, [], [], env=env, threads=1, manifests=target, build=False,
                             timeout_secs=30, offline=True, pass_fds=())
                self.assertEqual((result.passed, result.failed), (count, 0), result.error_detail)
            subprocess.run([target / "debug/token_footprint_calibration"], env=env, check=True)

    def test_only_one_build_owns_the_home_alias_and_leaves_no_writable_state(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cache = root / "cache"
            first, second = root / "first", root / "second"
            first.mkdir()
            second.mkdir()
            with cargo_home_slot(cache, first) as slot:
                self.assertIsNotNone(slot)
                alias = slot.path
                (alias / "marker").touch()
                with cargo_home_slot(cache, second) as busy:
                    self.assertIsNone(busy)
                self.assertEqual(alias.resolve(), first)
            self.assertFalse(alias.is_symlink())
            alias.symlink_to(first)  # Simulate a stopped worker leaving its alias.
            with cargo_home_slot(cache, second) as stable:
                self.assertEqual(stable.path, alias)
                self.assertFalse((stable.path / "marker").exists())
            self.assertTrue((first / "marker").is_file())
            alias.mkdir()  # Never follow, reuse or delete an unexpected directory.
            with cargo_home_slot(cache, second) as blocked:
                self.assertIsNone(blocked)
            self.assertTrue(alias.is_dir())

    def test_surviving_compile_keeps_the_alias_lease_after_parent_exit(self) -> None:
        import runpy

        run = runpy.run_path(str(REPO_ROOT / "tools/gate"))["_run_parallel"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cache = root / "cache"
            home = root / "home"
            home.mkdir()
            with cargo_home_slot(cache, home) as slot:
                self.assertIsNotNone(slot)
                # Exercise the actual phase-1 dispatch, including close_fds.
                probe = [sys.executable, "-c", (
                    "import os, sys; "
                    "assert os.path.samestat(os.fstat(int(sys.argv[1])), os.stat(sys.argv[2]))"
                ), str(slot.fd), str(cache / "build-cargo-home.lock")]
                result, = run([("build-tests", probe, root, {"CARGO_HOME": str(slot.path)}, None)],
                              cargo_home=slot)
                self.assertEqual(result[1], 0, result[2])
                # Model a gate losing its last descriptor before the compiler
                # exits. The child is held by stdin so no scheduling sleeps enter.
                child = subprocess.Popen([sys.executable, "-c", "import sys; sys.stdin.read()"],
                                         stdin=subprocess.PIPE, pass_fds=(slot.fd,))
            with child:
                with cargo_home_slot(cache, root / "next") as busy:
                    self.assertIsNone(busy)
                child.communicate(timeout=5)
            with cargo_home_slot(cache, root / "next") as available:
                self.assertIsNotNone(available)

    def test_sanitize_strips_workspace_crates_keeps_external_and_handles_locks_and_corruption(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            src_target = tmp / "src-target"
            deps = src_target / "debug/deps"
            deps.mkdir(parents=True)
            (deps / "libserde-1234.rlib").write_text("ext", encoding="utf-8")
            (deps / "libtze_hud_scene-9999.rlib").write_text("ws", encoding="utf-8")
            (deps / "tze_hud_scene-9999.d").write_text("ws", encoding="utf-8")

            win = Path("x86_64-pc-windows-gnu/debug/deps")
            (src_target / win).mkdir(parents=True)
            (src_target / win / "libserde-1234.rmeta").touch()
            (src_target / win / "libtze_hud_scene-9999.rmeta").touch()
            san = tmp / "sanitized"
            copied = sanitize_target_dir_external_only(src_target, san, {"tze_hud_scene"})
            self.assertEqual(copied, 2)
            self.assertTrue((san / win / "libserde-1234.rmeta").is_file())
            self.assertFalse((san / win / "libtze_hud_scene-9999.rmeta").exists())
            self.assertTrue((san / "debug/deps/libserde-1234.rlib").is_file())
            self.assertFalse((san / "debug/deps/libtze_hud_scene-9999.rlib").exists())
            self.assertFalse((san / "debug/deps/tze_hud_scene-9999.d").exists())

            # Busy LOCK_EX causes immediate non-blocking fallback (returns False).
            cache_dir = tmp / "cache"
            dep_root = cache_dir / "dep-cache"
            entry = dep_root / "k1"
            (entry / "target/debug/deps").mkdir(parents=True)
            (entry / "target/debug/deps/libserde-1.rlib").write_text("ext", encoding="utf-8")
            (entry / ".manifest.json").write_text(json.dumps({
                "schema": 2, "key": "k1", "payload_sha256": _payload_digest(entry / "target"),
            }), encoding="utf-8")
            lock_path = dep_root / "k1.lock"
            fd = os.open(str(lock_path), os.O_RDWR | os.O_CREAT, 0o664)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                self.assertFalse(try_restore_dep_cache(cache_dir, "k1", tmp / "restore-busy"))
            finally:
                fcntl.flock(fd, fcntl.LOCK_UN)
                os.close(fd)

            # Unexpected objects in a cache slot must not prevent a cold gate.
            (dep_root / "broken/target").mkdir(parents=True)
            (dep_root / "broken.lock").mkdir()
            self.assertFalse(try_restore_dep_cache(cache_dir, "broken", tmp / "restore-broken"))
            self.assertFalse(try_publish_dep_cache(cache_dir, "broken", src_target, export_dir=tmp, env={}))
            # Once unlocked, restore succeeds; corrupt manifest self-heals to miss.
            self.assertTrue(try_restore_dep_cache(cache_dir, "k1", tmp / "restore-ok"))
            self.assertTrue((tmp / "restore-ok/debug/deps/libserde-1.rlib").is_file())
            self.assertFalse(try_restore_dep_cache(cache_dir, "k1", tmp / "restore-ok"))
            (entry / "target/debug/deps/libserde-1.rlib").write_text("bad")
            self.assertFalse(try_restore_dep_cache(cache_dir, "k1", tmp / "restore-damaged"))
            self.assertFalse((tmp / "restore-damaged").exists())
            (entry / "target/debug/deps/libserde-1.rlib").write_text("ext")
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

            # 1b. Narrowed pytest file under scripts/tests/ exercises strict pytest plugin in isolated view!
            (repo / "tests/test_smoke.py").write_text(
                "# Spec: REQ-SYN-001\nimport unittest\nclass Ok(unittest.TestCase):\n    def test_ok(self):\n        self.assertTrue(True)\n",
                encoding="utf-8",
            )
            (repo / "scripts/tests").mkdir(parents=True, exist_ok=True)
            (repo / "scripts/tests/test_narrow_pytest.py").write_text(
                "# test-reuse: inputs data/allowed.txt\n"
                "import pathlib\n"
                "def test_reads_allowed():\n"
                "    assert pathlib.Path('data/allowed.txt').read_text().strip() == 'ok'\n",
                encoding="utf-8",
            )
            _git(repo, "add", "tests/test_smoke.py", "scripts/tests/test_narrow_pytest.py")
            _git(repo, "commit", "-q", "-m", "add narrowed pytest\n\nReview: 1 round — test")
            r_py_iso = subprocess.run(
                [sys.executable, str(repo / "tools/gate"), "--repo", str(repo)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                close_fds=True,
            )
            self.assertEqual(r_py_iso.returncode, 0, r_py_iso.stdout + r_py_iso.stderr)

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
