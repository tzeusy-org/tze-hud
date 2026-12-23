"""Shared stdlib helpers for tools/gate, tools/land, tools/run-tests, and tools/watch-main."""

from __future__ import annotations

from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
import tomllib
from typing import Any, Iterator, Mapping


GIT_STRIP_ENV_VARS = (
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_REPLACE_REF_BASE",
    "GIT_NAMESPACE",
    "GIT_SHALLOW_FILE",
    "GIT_PREFIX",
)

REQ_ID_RE = re.compile(r"\bREQ-[A-Z][A-Z0-9]*-[0-9]{3}\b")

LVP_ICD_CANDIDATES = (
    Path("/usr/share/vulkan/icd.d/lvp_icd.x86_64.json"),
    Path("/usr/share/vulkan/icd.d/lvp_icd.json"),
)


class HostPrereqError(RuntimeError):
    """Host or offline-store prerequisite failure (mapped to exit code 2)."""


class GateError(RuntimeError):
    """Repository or gate contract failure (mapped to exit code 1)."""


def clean_git_env(base_env: Mapping[str, str] | None = None) -> dict[str, str]:
    """Return an environment stripped of caller repo-selecting git overrides."""
    src = os.environ if base_env is None else base_env
    env = {k: v for k, v in src.items() if k not in GIT_STRIP_ENV_VARS}
    env["GIT_NO_REPLACE_OBJECTS"] = "1"
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["LC_ALL"] = "C"
    return env


def run_git(
    args: list[str],
    *,
    cwd: Path,
    env: Mapping[str, str] | None = None,
    check: bool = True,
    text: bool = True,
) -> subprocess.CompletedProcess[Any]:
    """Run git with clean repo-selection hygiene and close_fds=True."""
    git_env = clean_git_env(env)
    return subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        env=git_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=text,
        check=check,
        close_fds=True,
    )


def git_repo_root(cwd: Path) -> Path:
    res = run_git(["rev-parse", "--show-toplevel"], cwd=cwd, check=False)
    if res.returncode != 0:
        raise GateError(f"not inside a git repository: {cwd}")
    return Path(res.stdout.strip()).resolve()


def git_common_dir(cwd: Path) -> Path:
    res = run_git(["rev-parse", "--git-common-dir"], cwd=cwd, check=False)
    if res.returncode != 0:
        raise GateError(f"cannot locate git common dir from {cwd}")
    raw = Path(res.stdout.strip())
    if not raw.is_absolute():
        raw = (cwd / raw).resolve()
    return raw.resolve()


def cache_root(common_dir: Path) -> Path:
    """Clone-local cache root shared across worktrees; never caller-overridable."""
    return common_dir / "tze-cache"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def read_toolchain_spec(repo_root: Path) -> tuple[str, list[str]]:
    """Parse rust-toolchain.toml returning (channel, components)."""
    tc_path = repo_root / "rust-toolchain.toml"
    if not tc_path.is_file():
        return ("", [])
    data = tomllib.loads(tc_path.read_text(encoding="utf-8"))
    tc = data.get("toolchain", {})
    channel = str(tc.get("channel", "")).strip()
    components = [str(c) for c in tc.get("components", [])]
    return (channel, components)


@dataclass(frozen=True)
class HostToolsResult:
    bin_dir: Path
    digest: str
    resolved: dict[str, Path]


def _resolve_rustup_binary(
    tool_name: str,
    toolchain_channel: str,
    caller_env: Mapping[str, str],
) -> Path:
    rustup = shutil.which("rustup", path=caller_env.get("PATH"))
    if rustup:
        cmd = [rustup, "which"]
        if toolchain_channel:
            cmd.extend(["--toolchain", toolchain_channel])
        cmd.append(tool_name)
        res = subprocess.run(
            cmd,
            env=dict(caller_env),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )
        if res.returncode == 0 and res.stdout.strip():
            resolved = Path(res.stdout.strip()).resolve()
            if resolved.is_file():
                return resolved
        raise HostPrereqError(
            f"pinned toolchain '{toolchain_channel}' missing binary '{tool_name}': {res.stderr.strip()}"
        )
    direct = shutil.which(tool_name, path=caller_env.get("PATH"))
    if not direct:
        raise HostPrereqError(f"required toolchain binary '{tool_name}' not found")
    return Path(direct).resolve()


def build_curated_host_tools(
    manifest_path: Path,
    bin_dir: Path,
    *,
    toolchain_channel: str,
    caller_env: Mapping[str, str],
    python_override: Path | None = None,
) -> HostToolsResult:
    """Resolve declared host tools, verify versions, hash bytes+probes, and populate symlink-only bin_dir."""
    if not manifest_path.is_file():
        raise GateError(f"missing host-tools manifest: {manifest_path}")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    bin_dir.mkdir(parents=True, exist_ok=True)

    caller_path = caller_env.get("PATH", "")
    hasher = hashlib.sha256()
    hasher.update(sha256_file(manifest_path).encode("ascii"))
    hasher.update(b"\n")
    resolved_map: dict[str, Path] = {}

    def process_entry(entry: dict[str, Any], *, required: bool) -> None:
        name = str(entry["name"])
        use_rustup = bool(entry.get("rustup_toolchain", False))
        real_path: Path | None = None
        if name == "python3" and python_override is not None and python_override.is_file():
            real_path = python_override.resolve()
        elif use_rustup:
            try:
                real_path = _resolve_rustup_binary(name, toolchain_channel, caller_env)
            except HostPrereqError:
                if required:
                    raise
                return
        else:
            found = shutil.which(name, path=caller_path)
            if not found:
                if required:
                    raise HostPrereqError(f"required host tool missing from PATH: {name}")
                return
            real_path = Path(found).resolve()

        if not real_path.is_file():
            if required:
                raise HostPrereqError(f"resolved host tool is not a regular file: {name} -> {real_path}")
            return

        # Probe binary directly (never through shims).
        probe_args = [str(a) for a in entry.get("probe", [])]
        ignore_exit = bool(entry.get("ignore_probe_exit", False))
        probe_env = {"PATH": str(real_path.parent), "LC_ALL": "C"}
        if use_rustup and "RUSTUP_HOME" in caller_env:
            probe_env["RUSTUP_HOME"] = caller_env["RUSTUP_HOME"]
        probe_target = str(python_override) if (name == "python3" and python_override is not None) else str(real_path)
        proc = subprocess.run(
            [probe_target, *probe_args],
            env=probe_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )
        if not ignore_exit and proc.returncode != 0:
            if required:
                raise HostPrereqError(
                    f"host tool probe failed for {name} ({real_path}): exit={proc.returncode} stderr={proc.stderr.strip()}"
                )
            return

        probe_out = (proc.stdout or proc.stderr or "").strip()
        version_regex = entry.get("version_regex")
        if version_regex:
            if not re.search(str(version_regex), probe_out, re.MULTILINE):
                raise HostPrereqError(
                    f"host tool version mismatch for {name}: expected /{version_regex}/, got {probe_out!r}"
                )

        file_digest = sha256_file(real_path)
        hasher.update(f"{name}\0{file_digest}\0{probe_out}\n".encode("utf-8"))
        resolved_map[name] = real_path

        link = bin_dir / name
        if link.exists() or link.is_symlink():
            link.unlink()
        if name == "python3" and python_override is not None and python_override.is_symlink():
            # Preserve venv site-packages while keeping bin_dir 100% symlink-only.
            abs_py = Path(os.path.abspath(python_override))
            link.symlink_to(abs_py)
            venv_root = abs_py.parent.parent
            if (venv_root / "pyvenv.cfg").is_file():
                for vitem in ("pyvenv.cfg", "lib", "lib64"):
                    vsrc = venv_root / vitem
                    vdst = bin_dir.parent / vitem
                    if vsrc.exists() and not vdst.exists() and not vdst.is_symlink():
                        vdst.symlink_to(vsrc)
        else:
            link.symlink_to(real_path)

    for entry in manifest.get("required", []):
        process_entry(entry, required=True)
    for entry in manifest.get("optional", []):
        process_entry(entry, required=False)

    return HostToolsResult(bin_dir=bin_dir, digest=hasher.hexdigest(), resolved=resolved_map)


@dataclass(frozen=True)
class OfflineStores:
    cargo_home: Path
    python_exe: Path
    lvp_icd: Path | None
    windows_gnu_installed: bool


def discover_offline_stores(
    repo_root: Path,
    caller_env: Mapping[str, str],
    *,
    require_cargo: bool = True,
    require_python_deps: bool = True,
    require_lvp: bool = True,
) -> OfflineStores:
    """Locate read-only offline Cargo cache, Python environment, and Mesa llvmpipe ICD."""
    # 1. Cargo offline cache
    cargo_candidate = caller_env.get("TZE_OFFLINE_CARGO_HOME") or caller_env.get("CARGO_HOME")
    if not cargo_candidate:
        home = caller_env.get("HOME")
        if home:
            cargo_candidate = str(Path(home) / ".cargo")
    cargo_home = Path(cargo_candidate).resolve() if cargo_candidate else Path("/nonexistent")
    if require_cargo:
        if not (cargo_home / "registry").is_dir():
            raise HostPrereqError(
                f"offline Cargo registry cache not found under {cargo_home} "
                "(set TZE_OFFLINE_CARGO_HOME or populate ~/.cargo/registry)"
            )

    # 2. Offline Python environment (preserve venv symlink path via abspath; never .resolve() it!)
    py_candidate = caller_env.get("TZE_OFFLINE_PYTHON")
    common_venv: Path | None = None
    try:
        cdir = git_common_dir(repo_root)
        cand_venv = cdir.parent / ".venv/bin/python3"
        if cand_venv.is_file():
            common_venv = Path(os.path.abspath(cand_venv))
    except Exception:
        common_venv = None

    sys_py = Path(os.path.abspath(sys.executable))
    sys_py_is_venv = (sys_py.parent.parent / "pyvenv.cfg").is_file()

    if py_candidate:
        python_exe = Path(os.path.abspath(py_candidate))
    elif (repo_root / ".venv/bin/python3").is_file():
        python_exe = Path(os.path.abspath(repo_root / ".venv/bin/python3"))
    elif common_venv is not None:
        python_exe = common_venv
    elif sys_py_is_venv:
        python_exe = sys_py
    else:
        found_py = shutil.which("python3", path=caller_env.get("PATH"))
        python_exe = Path(os.path.abspath(found_py)) if found_py else sys_py

    if not python_exe.is_file():
        raise HostPrereqError(f"offline Python interpreter missing: {python_exe}")

    if require_python_deps:
        probe = subprocess.run(
            [str(python_exe), "-c", "import pytest, grpc, google.protobuf, PIL, blake3"],
            env={"LC_ALL": "C"},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )
        if probe.returncode != 0:
            raise HostPrereqError(
                f"offline Python interpreter {python_exe} missing required test packages "
                f"(run `just bootstrap` or set TZE_OFFLINE_PYTHON): {probe.stderr.strip()}"
            )

    # 3. Mesa llvmpipe Vulkan ICD
    lvp_icd: Path | None = None
    for cand in LVP_ICD_CANDIDATES:
        if cand.is_file():
            lvp_icd = cand
            break
    if require_lvp and lvp_icd is None:
        raise HostPrereqError(
            "required Mesa llvmpipe Vulkan ICD missing "
            "(/usr/share/vulkan/icd.d/lvp_icd*.json; install mesa-vulkan-drivers)"
        )

    # 4. Detect windows-gnu rustup target presence without network access
    windows_gnu_installed = False
    rustup = shutil.which("rustup", path=caller_env.get("PATH"))
    if rustup:
        tc_channel, _ = read_toolchain_spec(repo_root)
        cmd = [rustup, "target", "list", "--installed"]
        if tc_channel:
            cmd.extend(["--toolchain", tc_channel])
        res = subprocess.run(
            cmd,
            env=dict(caller_env),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            close_fds=True,
        )
        if res.returncode == 0:
            windows_gnu_installed = "x86_64-pc-windows-gnu" in res.stdout.splitlines()

    return OfflineStores(
        cargo_home=cargo_home,
        python_exe=python_exe,
        lvp_icd=lvp_icd,
        windows_gnu_installed=windows_gnu_installed,
    )


def prepare_readonly_cargo_home(source_cargo_home: Path, ephemeral_cargo_home: Path) -> Path:
    """Create an ephemeral CARGO_HOME symlinking registry/git/advisory-dbs without mutating source."""
    ephemeral_cargo_home.mkdir(parents=True, exist_ok=True)
    for sub in ("registry", "git", "advisory-dbs"):
        src = source_cargo_home / sub
        if src.exists():
            dst = ephemeral_cargo_home / sub
            if dst.exists() or dst.is_symlink():
                dst.unlink()
            dst.symlink_to(src)
    # Write a minimal config ensuring offline + locked defaults and no caller ~/.cargo/config bleed.
    cfg = ephemeral_cargo_home / "config.toml"
    cfg.write_text("[net]\noffline = true\n", encoding="utf-8")
    return ephemeral_cargo_home


def check_submodules_in_tree(repo_root: Path, commit: str) -> list[str]:
    """Return any submodule (mode 160000) paths in the given commit tree."""
    res = run_git(["ls-tree", "-r", commit], cwd=repo_root)
    submodules: list[str] = []
    for line in res.stdout.splitlines():
        parts = line.split(None, 3)
        if len(parts) >= 4 and parts[0] == "160000":
            submodules.append(parts[3])
    return submodules


# Keep Linux admission in the gate's original helper set. Agents on an older
# branch extract only gate, _common and _cache when integrating newer commits.
# Always acquire gate/target, workers, GPU in that order. Only kernel locks
# are live. The lock files persist across commands.
def _cpus() -> list[int]:
    if hasattr(os, "sched_getaffinity"):
        return sorted(os.sched_getaffinity(0))
    return list(range(os.cpu_count() or 1))


def default_jobs() -> int:
    return max(1, min(12, len(_cpus()) // 2))


def target_lock_name(root: Path, target_dir: str | Path | None = None) -> str:
    target = (
        str(target_dir)
        if target_dir is not None and str(target_dir)
        else (os.environ.get("CARGO_TARGET_DIR") or os.environ.get("CARGO_BUILD_TARGET_DIR") or "target")
    )
    path = (root / target).resolve()
    return "target-" + hashlib.sha256(os.fsencode(path)).hexdigest()[:24]


def _acquire(stack: ExitStack, name: str, *, wait: bool = True) -> int | None:
    import fcntl

    path = Path.home() / ".cache/tze-hud/capacity" / f"{name}.lock"
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
        except OSError as exc:
            os.close(fd)
            if not wait and isinstance(exc, BlockingIOError):
                return None
            raise
        stack.callback(os.close, fd)
        return fd
    except OSError as exc:
        raise HostPrereqError(f"cannot lease {name}: {exc}") from exc


@contextmanager
def exclusive(name: str) -> Iterator[tuple[int, ...]]:
    """Report queue time separately, before any tool timeout starts."""
    if sys.platform != "linux":
        yield ()
        return
    with ExitStack() as stack:
        start = time.monotonic()
        label = name.split("-")[0]
        fd = _acquire(stack, name, wait=False)
        if fd is None:
            print(f"capacity: waiting for {label}", file=sys.stderr, flush=True)
            fd = _acquire(stack, name)
        print(f"capacity: {label} wait={time.monotonic() - start:.3f}s", file=sys.stderr, flush=True)
        yield (fd,)


@dataclass(frozen=True)
class Workers:
    jobs: int
    fds: tuple[int, ...] = ()


@contextmanager
def worker_slots(requested: int) -> Iterator[Workers]:
    """Lease at most one job per available CPU, including overlapping masks."""
    if sys.platform != "linux":
        yield Workers(requested)
        return
    start = time.monotonic()
    cpus = _cpus()
    # Spread simultaneous applicants across the mask, especially when full.
    offset = os.getpid() % len(cpus)
    cpus = cpus[offset:] + cpus[:offset]
    with ExitStack() as stack:
        held = []
        # A blocking lock on one arbitrary slot can strand an edit behind
        # a full build while other CPUs sit idle. Recheck the whole mask
        # with bounded backoff only when no slots at all are available.
        delay = 0.01
        while not held:
            for cpu in cpus:
                fd = _acquire(stack, f"cpu-{cpu}", wait=False)
                if fd is not None:
                    held.append(fd)
                    if len(held) == requested:
                        break
            if not held:
                if delay == 0.01:
                    print("capacity: waiting for workers", file=sys.stderr, flush=True)
                time.sleep(delay)
                delay = min(0.2, delay * 2)
        print(
            f"capacity: workers={len(held)}/{requested} wait={time.monotonic() - start:.3f}s",
            file=sys.stderr, flush=True,
        )
        yield Workers(len(held), tuple(held))
