"""Shared HUD endpoint and PSK resolution for the Python clients.

`HUD_HOST` (a host, `host:port`, or URL) names the HUD. The MCP URL, gRPC
target, and PSK file select it. New pairs retain the actual gRPC listener (or
its unavailability); legacy explicit clients retain the default gRPC port. The PSK lives in
`~/.config/tze-hud/<host>.psk` (mode 0600, written by `hud_pair.py`) and is
never printed: errors name the file, not its contents.
The stdio adapter has separate strict helpers for sole-host discovery and
private nonsecret endpoint records; explicit client APIs below keep their defaults.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
import sys
from pathlib import Path
from urllib.parse import urlsplit

MCP_PORT = 9090
GRPC_PORT = 50051


class HudEnvError(Exception):
    """Misconfiguration; the message never contains a PSK."""


def project_meta() -> dict[str, str]:
    """Public project name only. Repo-local worktrees share their project's tab caption."""
    folder = Path(os.environ.get("CLAUDE_PROJECT_DIR") or os.getcwd())
    if folder.parent.name == ".worktrees":
        folder = folder.parent.parent
    name = "".join(c for c in folder.name if c.isprintable()).strip()
    return {"tze-hud/project": name.encode()[:128].decode(errors="ignore")} if name else {}


def config_dir() -> Path:
    return Path.home() / ".config" / "tze-hud"


def runtime_socket(pid: int, *, create: bool = False) -> Path | None:
    """Resolve the private hook socket without looking up a HUD or pairing key."""
    if sys.platform != "linux" or type(pid) is not int or pid <= 0:
        return None
    directory = Path.home() / ".cache" / "tze-hud" / "run"
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        candidate = Path(xdg)
        try:
            info = candidate.lstat() if candidate.is_absolute() else None
            if info and stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid():
                directory = candidate / "tze-hud"
        except OSError:
            pass
    path = directory / f"claude-{pid}.sock"
    if len(os.fsencode(path)) >= 108:
        return None
    try:
        if create:
            directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        info = directory.lstat()
        if (
            stat.S_ISDIR(info.st_mode)
            and info.st_uid == os.getuid()
            and stat.S_IMODE(info.st_mode) == 0o700
        ):
            return path
    except OSError:
        pass
    return None


def _split(raw: str | None) -> tuple[str, int | None]:
    raw = raw or os.environ.get("HUD_HOST", "")
    if not raw:
        raise HudEnvError("HUD_HOST is not set (host, host:port, or URL of the HUD)")
    parts = urlsplit(raw if "//" in raw else f"//{raw}")
    if not parts.hostname:
        raise HudEnvError(f"cannot read a host from {raw!r}")
    return parts.hostname, parts.port


def hostname(raw: str | None = None) -> str:
    return _split(raw)[0]


def mcp_url(raw: str | None = None) -> str:
    host, port = _split(raw)
    rendered = f"[{host}]" if ":" in host else host
    return f"http://{rendered}:{port or MCP_PORT}/mcp"


def base_url(raw: str | None = None) -> str:
    """Origin of the MCP port (for /pair and /admin/*)."""
    return mcp_url(raw).removesuffix("/mcp")


def grpc_target(raw: str | None = None) -> str:
    host = hostname(raw)
    record = _endpoint_record(host)
    if record and record["schema"] == 2:
        if record["grpc_target"] is None:
            raise HudEnvError("paired HUD has no available gRPC listener; re-pair after it binds or select --target explicitly")
        return record["grpc_target"]
    # Legacy pairs did not retain transport availability or custom gRPC ports.
    rendered = f"[{host}]" if ":" in host else host
    return f"{rendered}:{GRPC_PORT}"


def psk_path(raw: str | None = None) -> Path:
    return config_dir() / f"{hostname(raw)}.psk"


def load_psk(raw: str | None = None, env: str | None = None) -> str:
    """The agent PSK: environment variable `env` if given and set, else the file."""
    if env and os.environ.get(env):
        return os.environ[env]
    path = psk_path(raw)
    try:
        mode = path.stat().st_mode & 0o777
        value = path.read_text(encoding="utf-8").strip() if not mode & 0o077 else ""
    except OSError:
        mode, value = 0, ""
    if mode & 0o077:
        raise HudEnvError(f"{path} is mode {mode:03o}; run chmod 600 on it (or re-pair)")
    if not value:
        raise HudEnvError(f"no PSK at {path}; pair first: hud_pair.py --code <code>")
    return value


def resolve(url: str | None = None, psk_env: str | None = None) -> tuple[str, str]:
    """(mcp_url, psk) from an explicit URL or HUD_HOST; PSK from env or file."""
    return mcp_url(url), load_psk(url, psk_env)


PAIR_COMMAND = "python3 .claude/skills/user-test/scripts/hud_pair.py --host <HUD-address[:port]> --code <on-screen-code>"


def _adapter_url(raw: str) -> tuple[str, str]:
    """Strict adapter-only HTTP origin; ordinary explicit client helpers stay unchanged."""
    try:
        parts = urlsplit(raw if "://" in raw else f"http://{raw}")
        host = parts.hostname
        port = parts.port if parts.port is not None else MCP_PORT
        if (
            parts.scheme != "http" or not host or not 1 <= port <= 65535
            or parts.username is not None or parts.password is not None
            or parts.query or parts.fragment or parts.path not in ("", "/", "/mcp")
            or re.search(r"[^a-zA-Z0-9_.:\-]", host)
        ):
            raise ValueError
    except ValueError:
        raise HudEnvError("invalid HUD endpoint; use an HTTP host[:port], without variables or credentials") from None
    rendered = f"[{host}]" if ":" in host else host
    return host, f"http://{rendered}:{port}/mcp"


def _private_bytes(path: Path, limit: int) -> bytes:
    """Read only the selected owner-private regular file, without following its symlink."""
    try:
        directory = path.parent.lstat()
        if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.getuid() or directory.st_mode & 0o077:
            raise HudEnvError("unsafe HUD pairing directory; re-pair privately")
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
                raise HudEnvError("unsafe selected HUD file; re-pair privately")
            data = os.read(fd, limit + 1)
            if len(data) > limit:
                raise HudEnvError("oversized selected HUD file; re-pair")
            return data
        finally:
            os.close(fd)
    except OSError:
        raise HudEnvError(f"cannot read selected private HUD file; pair first: {PAIR_COMMAND}") from None


def _endpoint_record(host: str) -> dict | None:
    path = config_dir() / f"{host}.endpoint.json"
    if not os.path.lexists(path):
        return None
    try:
        record = json.loads(_private_bytes(path, 4096))
        if not isinstance(record, dict) or type(record.get("schema")) is not int:
            raise ValueError
        keys = {"schema", "mcp_url", "psk_sha256"}
        if record["schema"] == 2:
            keys.add("grpc_target")
        elif record["schema"] != 1:
            raise ValueError
        if set(record) != keys:
            raise ValueError
        found_host, url = _adapter_url(record["mcp_url"])
        if found_host != host or url != record["mcp_url"]:
            raise ValueError
        if not isinstance(record["psk_sha256"], str) or not re.fullmatch(r"[0-9a-f]{64}", record["psk_sha256"]):
            raise ValueError
        if record["schema"] == 2 and record["grpc_target"] is not None:
            target = record["grpc_target"]
            if not isinstance(target, str):
                raise ValueError
            parts = urlsplit(f"//{target}")
            if (not parts.hostname or parts.port is None or not 1 <= parts.port <= 65535
                    or parts.username is not None or parts.password is not None
                    or parts.path or parts.query or parts.fragment
                    or re.search(r"[^a-zA-Z0-9_.:\-]", parts.hostname)):
                raise ValueError
        return record
    except (ValueError, TypeError, KeyError, UnicodeError):
        raise HudEnvError("invalid HUD endpoint record; re-pair, no default-port fallback") from None


def adapter_endpoint() -> dict:
    """Pin a nonsecret endpoint once; discovery inspects names/stats, never key contents."""
    raw = os.environ.get("HUD_HOST", "")
    if raw:
        host, url = _adapter_url(raw)
        _endpoint_record(host)  # Present malformed metadata is never a silent fallback.
        return {"host": host, "url": url, "explicit": True}
    try:
        directory = config_dir().lstat()
        if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.getuid() or directory.st_mode & 0o077:
            raise HudEnvError("unsafe HUD pairing directory; re-pair privately")
        candidates = []
        for path in config_dir().iterdir():
            if not path.name.endswith(".psk"):
                continue
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
                raise HudEnvError("unsafe HUD pairing file; re-pair privately")
            name = path.name.removesuffix(".psk")
            host, _ = _adapter_url(f"[{name}]" if ":" in name else name)
            if name != host:
                raise HudEnvError("invalid HUD pairing filename; select HUD_HOST explicitly")
            candidates.append(host)
    except FileNotFoundError:
        candidates = []
    except OSError:
        raise HudEnvError("cannot inspect HUD pairing directory") from None
    if not candidates:
        raise HudEnvError(f"no paired HUD; run {PAIR_COMMAND}")
    if len(candidates) != 1:
        raise HudEnvError("multiple paired HUDs; set HUD_HOST to the intended host[:port]")
    host = candidates[0]
    record = _endpoint_record(host)
    _, legacy = _adapter_url(f"[{host}]" if ":" in host else host)
    return {"host": host, "url": record["mcp_url"] if record else legacy, "explicit": False}


def adapter_key(endpoint: dict) -> str:
    """Load just the selected key before auth; rotation cannot retarget a running adapter."""
    host = endpoint["host"]
    try:
        key = _private_bytes(config_dir() / f"{host}.psk", 256).decode("utf-8").strip()
    except UnicodeError:
        raise HudEnvError("invalid selected HUD key; re-pair") from None
    if not key or re.search(r"[\r\n]", key):
        raise HudEnvError("invalid selected HUD key; re-pair")
    record = _endpoint_record(host)
    if record:
        if record["psk_sha256"] != hashlib.sha256(key.encode()).hexdigest():
            raise HudEnvError("stale HUD endpoint record; re-pair")
        if not endpoint["explicit"] and record["mcp_url"] != endpoint["url"]:
            raise HudEnvError("HUD endpoint changed; reconnect the MCP client")
    elif not endpoint["explicit"]:
        _, legacy = _adapter_url(f"[{host}]" if ":" in host else host)
        if endpoint["url"] != legacy:
            raise HudEnvError("HUD endpoint record disappeared; reconnect or re-pair")
    return key


def _parent(pid: int) -> int | None:
    try:
        text = Path(f"/proc/{pid}/stat").read_text()
        return int(text[text.rindex(")") + 2:].split()[1])
    except (OSError, ValueError, IndexError):
        return None


def session_path(owner: int) -> Path:
    """The private session record the stdio adapter keeps for its client
    process `owner` (the Claude process that launched it)."""
    return config_dir() / "sessions" / f"{owner}.json"


def waiter_path(owner: int) -> Path:
    """The background waiter lease file for client process `owner`."""
    return config_dir() / "sessions" / f"{owner}.waiter"


def waiter_live(owner: int) -> bool:
    """True when `owner`'s waiter lease names a live process."""
    path = waiter_path(owner)
    if not os.path.lexists(path):
        return False
    try:
        pid = int(_private_bytes(path, 64).decode("ascii").strip())
        if pid <= 0:
            return False
        os.kill(pid, 0)
        return True
    except PermissionError:
        return True
    except (HudEnvError, OSError, ValueError, UnicodeError):
        return False


def read_session_unacked(joined: dict) -> list[str]:
    """The client PID can outlive its scope. Check the same snapshot that supplies the IDs."""
    try:
        record = json.loads(_private_bytes(session_path(joined["owner"]), 16384))
        if any(record[k] != joined[k] for k in ("host", "url", "session")):
            return []
        items = record.get("unacked")
        return [i for i in items if isinstance(i, str)] if isinstance(items, list) else []
    except (HudEnvError, ValueError, TypeError, KeyError):
        return []


def write_session(owner: int, endpoint: dict, session: str, unacked: list[str] | None = None) -> None:
    """Record `session` for processes started under `owner` (mode 0600,
    replaced atomically). Never model-visible: only the session id and the
    nonsecret endpoint, never a key."""
    path = session_path(owner)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    directory = path.parent.lstat()
    if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.getuid():
        raise PermissionError("the HUD sessions directory is not this user's own")
    if directory.st_mode & 0o077:
        path.parent.chmod(0o700)  # Readers reject a loose directory.
    record = {"schema": 1, "host": endpoint["host"], "url": endpoint["url"],
              "session": session, "adapter": os.getpid()}
    if unacked:
        record["unacked"] = list(unacked)
    temp = path.with_name(f".{owner}.{os.getpid()}.tmp")
    temp.unlink(missing_ok=True)
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump(record, handle)
    os.replace(temp, path)


def remove_session(owner: int) -> None:
    """Drop this adapter's record (a successor's record is left alone)."""
    path = session_path(owner)
    try:
        if json.loads(path.read_text(encoding="utf-8")).get("adapter") == os.getpid():
            path.unlink()
    except (OSError, ValueError, AttributeError):
        pass


def inherited_session() -> dict | None:
    """The live stdio adapter session of the nearest ancestor process that
    has one (Linux/WSL), so a helper the model starts joins the model's own
    session; None when there is none."""
    pid = os.getppid()
    while pid and pid > 1:
        path = session_path(pid)
        if os.path.lexists(path):
            try:
                record = json.loads(_private_bytes(path, 16384))
                session, adapter = record["session"], record["adapter"]
                host, url = _adapter_url(record["url"])
                if host != record["host"] or not isinstance(session, str) or type(adapter) is not int:
                    raise ValueError
            except (HudEnvError, ValueError, TypeError, KeyError, UnicodeError):
                return None
            # A crashed adapter's record, or a reused pid, is not a session.
            return {"host": host, "url": url, "session": session, "owner": pid} if _parent(adapter) == pid else None
        pid = _parent(pid)
    return None


def main(argv: list[str]) -> int:
    """`mcp-headers`: the MCP client's `headersHelper` (JSON for the harness, not a terminal)."""
    if argv != ["mcp-headers"]:
        print("usage: hud_env.py mcp-headers", file=sys.stderr)
        return 2
    try:
        if re.search(r"[:/@]", os.environ.get("HUD_HOST", "")):
            raise HudEnvError("HUD_HOST must be a bare host for .mcp.json (no scheme or port)")
        print(json.dumps({"Authorization": f"Bearer {load_psk()}"}))
    except HudEnvError as error:
        print(f"hud_env: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
