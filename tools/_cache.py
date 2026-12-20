"""Clone-local 3-layer hermetic cache: gate-pass, dep-cache, and test-reuse with FLAKY detection."""

from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any, Iterator, Mapping


MAX_DEP_CACHE_ENTRIES = 6
TEST_REUSE_DIRECTIVE_RE = re.compile(r"^\s*(?:#|//)\s*test-reuse:\s*(.+?)\s*$")


class FlakyTestError(RuntimeError):
    """Raised when a previously failed cache key now passes (sticky .fail -> FLAKY)."""


def _atomic_write_json(path: Path, payload: Mapping[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def _open_lockfile(lock_path: Path) -> int:
    """Open a persistent lockfile (O_CLOEXEC, O_NOFOLLOW). Never unlink lockfiles."""
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_CLOEXEC", 0) | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(str(lock_path), flags, 0o664)
    os.set_inheritable(fd, False)
    return fd


# ── Layer 1: Tree-level gate-pass ────────────────────────────────────────────


def gate_pass_path(cache_dir: Path, tree_hash: str) -> Path:
    return cache_dir / "gate-pass" / tree_hash


def read_gate_pass(cache_dir: Path, tree_hash: str, host_digest: str) -> dict[str, Any] | None:
    path = gate_pass_path(cache_dir, tree_hash)
    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return None
    if (
        data.get("schema") == 1
        and data.get("tree_hash") == tree_hash
        and data.get("host_digest") == host_digest
        and int(data.get("suites", 0)) >= 1
        and int(data.get("passed", 0)) >= 1
    ):
        return data
    return None


def write_gate_pass(
    cache_dir: Path,
    *,
    tree_hash: str,
    commit_oid: str,
    host_digest: str,
    suites: int,
    passed: int,
) -> None:
    _atomic_write_json(
        gate_pass_path(cache_dir, tree_hash),
        {
            "schema": 1,
            "tree_hash": tree_hash,
            "commit_oid": commit_oid,
            "host_digest": host_digest,
            "suites": suites,
            "passed": passed,
        },
    )


def invalidate_gate_pass(cache_dir: Path, tree_hash: str) -> None:
    path = gate_pass_path(cache_dir, tree_hash)
    try:
        path.unlink()
    except FileNotFoundError:
        pass


# ── Layer 2: Content-addressed third-party dependency cache (dep-cache) ─────


@contextmanager
def _try_cache_lock(path: Path, kind: int) -> Iterator[int | None]:
    """Unavailable cache state is always a miss, including a bad lock path."""
    fd = None
    try:
        try:
            fd = _open_lockfile(path)
            fcntl.flock(fd, kind | fcntl.LOCK_NB)
        except OSError:
            yield None
            return
        yield fd
    finally:
        # A surviving compiler may still hold a duplicate after gate exit.
        # LOCK_UN would release the lease for that process as well.
        if fd is not None:
            os.close(fd)


@dataclass(frozen=True)
class CargoHomeSlot:
    path: Path
    fd: int


@contextmanager
def cargo_home_slot(cache_dir: Path, private_home: Path) -> Iterator[CargoHomeSlot | None]:
    """Lease a stable spelling of the private registry path during compilation.

    Cargo fingerprints the lexical registry source path, even through symlinks.
    Only the alias is stable. The configuration and mutable files live in the
    gate's own temporary directory. A competing build stays cold and independent.
    """
    alias = cache_dir / "build-cargo-home"
    with _try_cache_lock(cache_dir / "build-cargo-home.lock", fcntl.LOCK_EX) as fd:
        if fd is None:
            yield None
            return
        try:
            # Under the lease a surviving symlink is crash residue. Never
            # follow it, remove its target or replace a regular file/directory.
            if alias.is_symlink():
                alias.unlink()
            alias.symlink_to(private_home, target_is_directory=True)
        except OSError:
            yield None
            return
        try:
            yield CargoHomeSlot(alias, fd)
        finally:
            if alias.is_symlink() and alias.readlink() == private_home:
                alias.unlink()


def compute_dep_cache_key(
    export_dir: Path,
    *,
    host_digest: str,
    profile_kind: str,
    extra_tag: str = "",
) -> str:
    """Key dep-cache strictly on lockfile, manifests, toolchain, host tools, OS/arch, profile."""
    h = hashlib.sha256()
    h.update(f"dep-cache-v2\0{os.uname().sysname}\0{os.uname().machine}\0{profile_kind}\0{extra_tag}\n".encode())
    h.update(f"host:{host_digest}\n".encode())
    key_files: list[Path] = []
    for rel in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".cargo/config.toml"):
        p = export_dir / rel
        if p.is_file():
            key_files.append(p)
    for manifest in sorted(export_dir.rglob("Cargo.toml")):
        if ".git" in manifest.parts or manifest in key_files:
            continue
        key_files.append(manifest)
    for p in sorted(set(key_files)):
        rel = p.relative_to(export_dir).as_posix()
        h.update(f"file:{rel}\0".encode("utf-8"))
        h.update(p.read_bytes())
        h.update(b"\n")
    return h.hexdigest()


def _external_and_workspace_crate_stems(export_dir: Path, env: Mapping[str, str]) -> tuple[set[str], set[str]]:
    """Return (external_allowlist_stems, workspace_stems) from full offline cargo metadata."""
    proc = subprocess.run(
        ["cargo", "metadata", "--locked", "--offline", "--all-features", "--format-version", "1"],
        cwd=str(export_dir),
        env=dict(env),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        close_fds=True,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"offline cargo metadata failed: {proc.stderr.strip()}")
    data = json.loads(proc.stdout)
    ws_ids = set(data.get("workspace_members", []))
    ws_stems: set[str] = set()
    ext_stems: set[str] = set()
    for pkg in data.get("packages", []):
        # Local path dependencies may be excluded from workspace membership.
        target_set = ws_stems if pkg.get("id") in ws_ids or not pkg.get("source") else ext_stems
        name = str(pkg["name"])
        target_set.add(name)
        target_set.add(name.replace("-", "_"))
        for tgt in pkg.get("targets", []):
            tname = str(tgt.get("name", ""))
            if tname:
                target_set.add(tname)
                target_set.add(tname.replace("-", "_"))
    ext_stems -= ws_stems
    return ext_stems, ws_stems


def _matches_any_stem(filename: str, stems: set[str]) -> bool:
    """True if a target artifact filename belongs to any stem in stems."""
    base_no_lib = filename[3:] if filename.startswith("lib") else filename
    for cand in (filename, base_no_lib):
        for stem in stems:
            if (
                cand == stem
                or cand.startswith(stem + "-")
                or cand.startswith(stem + ".")
                or cand.startswith("build_script_" + stem + "-")
            ):
                return True
    return False


def _is_workspace_artifact(filename: str, ws_stems: set[str]) -> bool:
    return _matches_any_stem(filename, ws_stems)


def sanitize_target_dir_external_only(
    src_target: Path,
    dst_target: Path,
    ws_stems: set[str],
    external_allowlist: set[str] | None = None,
) -> int:
    """Copy ONLY allowlisted external third-party dependency artifacts from src_target to dst_target."""
    copied = 0
    # A Windows cross-check produces both host build tools and target crates.
    for profile in ("debug", "x86_64-pc-windows-gnu/debug"):
        for sub in ("deps", "build", ".fingerprint"):
            s_dir = src_target / profile / sub
            if not s_dir.is_dir():
                continue
            d_dir = dst_target / profile / sub
            d_dir.mkdir(parents=True, exist_ok=True)
            for entry in sorted(s_dir.iterdir()):
                if _is_workspace_artifact(entry.name, ws_stems):
                    continue
                if external_allowlist is not None and not _matches_any_stem(entry.name, external_allowlist):
                    continue
                dst = d_dir / entry.name
                if entry.is_symlink():
                    raise ValueError("unexpected symlink in dependency artifacts")
                if entry.is_dir():
                    shutil.copytree(entry, dst, symlinks=True)
                elif entry.is_file():
                    shutil.copy2(entry, dst, follow_symlinks=False)
                else:
                    raise ValueError("unexpected dependency artifact type")
                copied += 1
    return copied


def _payload_digest(root: Path) -> str:
    """Bind copied names, permissions and bytes. No links to another build."""
    digest = hashlib.sha256()
    for path in sorted(root.rglob("*")):
        mode = path.lstat().st_mode
        digest.update(os.fsencode(path.relative_to(root)) + b"\0")
        digest.update(mode.to_bytes(4, "little"))
        if stat.S_ISDIR(mode):
            continue
        if not stat.S_ISREG(mode):
            raise ValueError("unexpected dependency cache file type")
        with path.open("rb") as stream:
            digest.update(hashlib.file_digest(stream, "sha256").digest())
    return digest.hexdigest()


def try_restore_dep_cache(cache_dir: Path, key: str, target_dir: Path) -> bool:
    """Non-blocking shared-flock restore of sanitized external deps; cold fallback if busy/corrupt."""
    dep_root = cache_dir / "dep-cache"
    entry_dir = dep_root / key
    lock_path = dep_root / f"{key}.lock"
    if not entry_dir.is_dir():
        return False
    with _try_cache_lock(lock_path, fcntl.LOCK_SH) as fd:
        if fd is None:
            return False
        manifest = entry_dir / ".manifest.json"
        if not manifest.is_file():
            return False
        try:
            meta = json.loads(manifest.read_text(encoding="utf-8"))
            if meta.get("schema") != 2 or meta.get("key") != key:
                return False
        except Exception:
            return False

        payload_dir = entry_dir / "target"
        if not payload_dir.is_dir() or payload_dir.is_symlink():
            return False
        # Corrupt or partial copies must never enter Cargo's build directory.
        if target_dir.exists() or target_dir.is_symlink():
            return False
        try:
            target_dir.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=target_dir.parent) as tmp:
                staged = Path(tmp) / "target"
                shutil.copytree(payload_dir, staged, symlinks=True)
                if _payload_digest(staged) != meta.get("payload_sha256"):
                    return False
                (entry_dir / ".atime").write_text(str(time.time()), encoding="utf-8")
                staged.rename(target_dir)
            return True
        except (OSError, ValueError):
            return False


def try_publish_dep_cache(
    cache_dir: Path,
    key: str,
    src_target: Path,
    *,
    export_dir: Path,
    env: Mapping[str, str],
) -> bool:
    """Non-blocking exclusive-flock publish of allowlist-sanitized external deps with LRU eviction."""
    dep_root = cache_dir / "dep-cache"
    entry_dir = dep_root / key
    lock_path = dep_root / f"{key}.lock"
    with _try_cache_lock(lock_path, fcntl.LOCK_EX) as fd:
        if fd is None:
            return False

        staging = dep_root / f".staging-{key}-{os.getpid()}"
        if staging.exists():
            shutil.rmtree(staging, ignore_errors=True)
        try:
            ext_stems, ws_stems = _external_and_workspace_crate_stems(export_dir, env)
            copied = sanitize_target_dir_external_only(
                src_target, staging / "target", ws_stems, external_allowlist=ext_stems
            )
            if copied == 0:
                shutil.rmtree(staging, ignore_errors=True)
                return False
            _atomic_write_json(
                staging / ".manifest.json",
                {
                    "schema": 2, "key": key, "copied_entries": copied,
                    "payload_sha256": _payload_digest(staging / "target"),
                },
            )
            (staging / ".atime").write_text(str(time.time()), encoding="utf-8")
            if entry_dir.exists():
                shutil.rmtree(entry_dir, ignore_errors=True)
            os.replace(staging, entry_dir)
        except Exception:
            shutil.rmtree(staging, ignore_errors=True)
            return False

        _evict_old_dep_cache_entries(dep_root, keep_key=key)
        return True


def _evict_old_dep_cache_entries(dep_root: Path, *, keep_key: str) -> None:
    """Bounded LRU eviction; skips busy entries and NEVER unlinks .lock files."""
    if not dep_root.is_dir():
        return
    entries: list[tuple[float, Path]] = []
    for p in dep_root.iterdir():
        if not p.is_dir() or p.name.startswith(".") or p.name == keep_key:
            continue
        atime_file = p / ".atime"
        try:
            ts = float(atime_file.read_text(encoding="utf-8").strip()) if atime_file.is_file() else p.stat().st_mtime
        except Exception:
            ts = 0.0
        entries.append((ts, p))
    entries.sort(key=lambda item: item[0], reverse=True)
    for _, old_dir in entries[MAX_DEP_CACHE_ENTRIES - 1 :]:
        lock_path = dep_root / f"{old_dir.name}.lock"
        with _try_cache_lock(lock_path, fcntl.LOCK_EX) as fd:
            if fd is not None:
                shutil.rmtree(old_dir, ignore_errors=True)


# ── Layer 3: Hermetic per-check / per-test pass reuse & sticky FLAKY check ──


@dataclass(frozen=True)
class NarrowingSpec:
    mode: str  # "whole-tree" or "narrowed"
    inputs: tuple[str, ...]  # relative paths included when narrowed


def parse_test_reuse_directives(file_path: Path, rel_path: str, export_dir: Path) -> NarrowingSpec:
    """Parse optional `# test-reuse: whole-tree` or `# test-reuse: inputs a b ...` directives."""
    whole_tree = False
    declared: set[str] = set()
    for line in file_path.read_text(encoding="utf-8", errors="replace").splitlines()[:40]:
        m = TEST_REUSE_DIRECTIVE_RE.match(line)
        if not m:
            continue
        body = m.group(1).strip()
        if body == "whole-tree":
            whole_tree = True
        elif body.startswith("inputs "):
            exp_resolved = export_dir.resolve()
            for tok in body[len("inputs ") :].split():
                cand = (exp_resolved / tok).resolve()
                if not cand.is_relative_to(exp_resolved):
                    raise ValueError(f"test-reuse input escapes repo root: {tok!r} in {rel_path}")
                if not cand.exists():
                    raise ValueError(f"test-reuse declared input does not exist: {tok!r} in {rel_path}")
                declared.add(cand.relative_to(exp_resolved).as_posix())
        else:
            raise ValueError(f"malformed test-reuse directive in {rel_path}: {body!r}")

    if whole_tree or not declared:
        return NarrowingSpec(mode="whole-tree", inputs=())
    declared.add(rel_path)
    return NarrowingSpec(mode="narrowed", inputs=tuple(sorted(declared)))


def collect_closure_files(export_dir: Path, spec: NarrowingSpec, *, always_include: tuple[str, ...] = ()) -> list[str]:
    """Expand a NarrowingSpec into sorted committed relative file paths."""
    root = export_dir.resolve()
    files: set[str] = set()
    if spec.mode == "whole-tree":
        for p in root.rglob("*"):
            if ".git" in p.relative_to(root).parts:
                continue
            if p.is_file() or p.is_symlink():
                files.add(p.relative_to(root).as_posix())
        return sorted(files)

    targets = list(spec.inputs) + list(always_include)
    for rel in targets:
        p = root / rel
        if p.is_dir():
            for child in p.rglob("*"):
                if ".git" in child.relative_to(root).parts:
                    continue
                if child.is_file() or child.is_symlink():
                    files.add(child.relative_to(root).as_posix())
        elif p.is_file() or p.is_symlink():
            files.add(p.relative_to(root).as_posix())
    return sorted(files)


def materialize_isolated_view(export_dir: Path, rel_files: list[str], view_dir: Path) -> Path:
    """Build a physically isolated directory containing ONLY rel_files (undeclared reads -> ENOENT)."""
    root = export_dir.resolve()
    allowed_set = set(rel_files)
    view_dir.mkdir(parents=True, exist_ok=True)
    for rel in rel_files:
        src = root / rel
        dst = view_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        if src.is_symlink():
            raw_target = os.readlink(src)
            if os.path.isabs(raw_target):
                raise ValueError(f"absolute symlink forbidden in isolated view: {rel} -> {raw_target}")
            resolved = src.resolve()
            if not resolved.is_relative_to(root):
                raise ValueError(f"escaping symlink forbidden in isolated view: {rel} -> {raw_target}")
            rel_target = resolved.relative_to(root).as_posix()
            if rel_target not in allowed_set:
                raise ValueError(
                    f"symlink points outside declared input closure: {rel} -> {rel_target}"
                )
            os.symlink(raw_target, dst)
        else:
            try:
                os.link(src, dst)
            except OSError:
                shutil.copy2(src, dst)
    return view_dir


def compute_test_reuse_key(
    export_dir: Path,
    *,
    check_id: str,
    rel_files: list[str],
    host_digest: str,
    limits: Mapping[str, Any],
    fixed_env: Mapping[str, str],
) -> str:
    """Compute complete input key over (path, mode, content), harness bytes, limits, env, host digest."""
    root = export_dir.resolve()
    h = hashlib.sha256()
    h.update(f"test-reuse-v1\0{check_id}\0{host_digest}\n".encode("utf-8"))
    h.update(json.dumps(dict(limits), sort_keys=True).encode("utf-8"))
    h.update(b"\n")
    h.update(json.dumps(dict(fixed_env), sort_keys=True).encode("utf-8"))
    h.update(b"\n")
    for rel in sorted(rel_files):
        p = root / rel
        st = p.lstat()
        mode = oct(st.st_mode & 0o777)
        if p.is_symlink():
            body = b"symlink:" + os.readlink(p).encode("utf-8")
        else:
            body = p.read_bytes()
        h.update(f"{rel}\0{mode}\0{len(body)}\0".encode("utf-8"))
        h.update(hashlib.sha256(body).hexdigest().encode("ascii"))
        h.update(b"\n")
    return h.hexdigest()


class StagedSubsetBuilder:
    """Shares build outputs across subset closures ONLY along monotone inclusion chains."""

    def __init__(self, target_dir: Path, ws_stems: set[str]) -> None:
        self.target_dir = target_dir
        self.ws_stems = ws_stems
        self.active_closure: set[str] | None = None

    def prepare_for_closure(self, closure_crates: set[str]) -> bool:
        """Return True if existing artifacts are monotonically reusable; False if purged."""
        if self.active_closure is None:
            self.active_closure = set(closure_crates)
            return True
        if self.active_closure.issubset(closure_crates):
            self.active_closure = set(closure_crates)
            return True
        # Incomparable or shrinking closure: purge workspace artifacts so zero stale outputs leak!
        debug_dir = self.target_dir / "debug"
        if debug_dir.is_dir():
            for sub in ("deps", "build", ".fingerprint"):
                s_dir = debug_dir / sub
                if not s_dir.is_dir():
                    continue
                for entry in list(s_dir.iterdir()):
                    if _is_workspace_artifact(entry.name, self.ws_stems):
                        if entry.is_dir():
                            shutil.rmtree(entry, ignore_errors=True)
                        else:
                            entry.unlink(missing_ok=True)
        self.active_closure = set(closure_crates)
        return False


def lookup_test_reuse_pass(cache_dir: Path, key: str) -> dict[str, Any] | None:
    """Return verified cached pass evidence iff `.pass` exists AND `.fail` does NOT exist."""
    reuse_dir = cache_dir / "test-reuse"
    pass_path = reuse_dir / f"{key}.pass"
    fail_path = reuse_dir / f"{key}.fail"
    if not pass_path.is_file() or fail_path.is_file():
        return None
    fd = _open_lockfile(reuse_dir / f"{key}.lock")
    try:
        fcntl.flock(fd, fcntl.LOCK_SH)
        if fail_path.is_file() or not pass_path.is_file():
            return None
        try:
            data = json.loads(pass_path.read_text(encoding="utf-8"))
            if data.get("schema") == 1 and data.get("key") == key:
                return data
            return None
        except Exception:
            return None
    finally:
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)


def record_test_reuse_outcome(
    cache_dir: Path,
    *,
    key: str,
    tree_hash: str,
    passed: bool,
    evidence: Mapping[str, Any],
) -> None:
    """Atomically record sticky .fail or .pass under LOCK_EX; raise FlakyTestError on pass-after-fail!"""
    reuse_dir = cache_dir / "test-reuse"
    pass_path = reuse_dir / f"{key}.pass"
    fail_path = reuse_dir / f"{key}.fail"
    fd = _open_lockfile(reuse_dir / f"{key}.lock")
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        if not passed:
            # Record sticky .fail, remove stale .pass and tree-level gate-pass!
            _atomic_write_json(
                fail_path,
                {
                    "schema": 1,
                    "key": key,
                    "tree_hash": tree_hash,
                    "evidence": dict(evidence),
                },
            )
            pass_path.unlink(missing_ok=True)
            invalidate_gate_pass(cache_dir, tree_hash)
            return

        # Passed: re-check sticky .fail atomically under LOCK_EX -> FLAKY!
        if fail_path.is_file():
            pass_path.unlink(missing_ok=True)
            invalidate_gate_pass(cache_dir, tree_hash)
            raise FlakyTestError(
                f"FLAKY: test-reuse key {key[:16]} previously failed (.fail marker present) "
                "and now passed; refusing to overwrite sticky failure and invalidating tree-pass"
            )

        _atomic_write_json(
            pass_path,
            {
                "schema": 1,
                "key": key,
                "tree_hash": tree_hash,
                "evidence": dict(evidence),
            },
        )
    finally:
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)
