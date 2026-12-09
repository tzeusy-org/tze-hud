#!/usr/bin/env python3
"""Measure per-session HUD model-visible tokens by stage from local Claude Code transcripts.

Reads Claude Code JSONL transcripts offline, counts HUD-related tool calls,
results, and skill loads without printing transcript text, and prints either a
compact per-session table or JSON summary.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import pathlib
import re
import shlex
import sys
from typing import Any, Callable

STAGES = (
    "skill_load",
    "tools_list",
    "discovery",
    "publish",
    "input_wait",
    "clear_hold",
)

HUD_SKILL_NAMES = ("th-hud-publish", "hud-projection")
HUD_MCP_STAGES = {
    "hud_surfaces": "discovery",
    "hud_discover": "discovery",
    "hud_publish": "publish",
    "hud_input": "input_wait",
    "hud_clear": "clear_hold",
    "hud_hold": "clear_hold",
    "tools/list": "tools_list",
    "tools_list": "tools_list",
}

SEGMENT_SPLIT_RE = re.compile(r"(?:\r?\n|&&|\|\||[;|])")
ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=.*$")
HUD_TOOL_QUERY_RE = re.compile(
    r"(?:tze[-_]hud|\bhud_(?:surfaces|discover|publish|input|clear|hold)\b)",
    re.IGNORECASE,
)
CONVERSATION_ENTRY_TYPES = frozenset({"assistant", "user", "system"})


def approx_token_count(text: str) -> int:
    """Deterministic offline chars/4 token estimator."""
    if not text:
        return 0
    return max(1, len(text) // 4)


def make_tokenizer(approx: bool = False) -> tuple[str, Callable[[str], int]]:
    """Return (label, count_fn) using o200k_base tiktoken when available."""
    if approx:
        return ("approx:chars/4", approx_token_count)
    try:
        import tiktoken  # type: ignore[import-not-found]

        encoding = tiktoken.get_encoding("o200k_base")
    except Exception:
        return ("approx:chars/4 (tiktoken unavailable)", approx_token_count)
    return (
        "o200k_base",
        lambda text: len(encoding.encode(text, disallowed_special=())) if text else 0,
    )


def _canonical_mcp_tool(name: str) -> str | None:
    lower = name.strip().lower()
    if lower in HUD_MCP_STAGES:
        return lower
    if lower.startswith("mcp__"):
        parts = lower.split("__")
        if len(parts) >= 3 and parts[-1] in HUD_MCP_STAGES:
            return parts[-1]
    return None


def _matches_hud_skill_name(value: str) -> bool:
    normalized = value.strip().lower().replace("\\", "/")
    if not normalized:
        return False
    for skill in HUD_SKILL_NAMES:
        if (
            normalized == skill
            or normalized.endswith(f":{skill}")
            or normalized.endswith(f"/{skill}")
        ):
            return True
    return False


def _matches_hud_skill_path(file_path: str) -> bool:
    parts = [part.lower() for part in pathlib.PurePosixPath(file_path.replace("\\", "/")).parts]
    return any(skill in parts for skill in HUD_SKILL_NAMES)


def _split_tokens(segment: str) -> list[str]:
    try:
        return shlex.split(segment)
    except ValueError:
        return segment.split()


def _first_positional(tokens: list[str]) -> str:
    pos = 0
    while pos < len(tokens):
        tok = tokens[pos]
        if tok.startswith("-"):
            pos += (
                2
                if ("=" not in tok and pos + 1 < len(tokens) and not tokens[pos + 1].startswith("-"))
                else 1
            )
            continue
        return tok
    return ""


def _classify_bash_command(command: str) -> str | None:
    """Classify a Bash command only when it actually invokes a HUD helper script."""
    for raw_segment in SEGMENT_SPLIT_RE.split(command):
        tokens = _split_tokens(raw_segment.strip())
        if not tokens:
            continue
        idx = 0
        while idx < len(tokens):
            if ENV_ASSIGN_RE.match(tokens[idx]):
                idx += 1
                continue
            base = pathlib.PurePosixPath(tokens[idx].replace("\\", "/")).name.lower()
            if base in {"env", "command", "nohup"}:
                idx += 1
                while idx < len(tokens) and (
                    tokens[idx].startswith("-") or ENV_ASSIGN_RE.match(tokens[idx])
                ):
                    idx += 1
                continue
            if base == "timeout":
                idx += 1
                while idx < len(tokens) and tokens[idx].startswith("-"):
                    flag = tokens[idx]
                    idx += 1
                    if flag in {"-k", "--kill-after", "-s", "--signal"} and idx < len(tokens):
                        idx += 1
                if idx < len(tokens):
                    idx += 1  # positional <duration>
                continue
            if base == "uv" and idx + 1 < len(tokens) and tokens[idx + 1] == "run":
                idx += 2
                while idx < len(tokens) and tokens[idx].startswith("-"):
                    flag = tokens[idx]
                    idx += 1
                    if flag in {"--python", "--with", "--with-requirements"} and idx < len(tokens):
                        idx += 1
                continue
            if base in {"python", "python3"} or re.fullmatch(r"python3\.\d+", base):
                idx += 1
                while idx < len(tokens) and tokens[idx].startswith("-"):
                    idx += 1
                continue
            break
        if idx >= len(tokens):
            continue
        script = pathlib.PurePosixPath(tokens[idx].replace("\\", "/")).name.lower()
        rest = [tok.lower() for tok in tokens[idx + 1 :]]
        if script == "publish.py":
            if any(tok in {"--list-surfaces", "surfaces", "discover"} for tok in rest):
                return "discovery"
            if any(
                tok in {"--clear", "--hold"}
                or tok.startswith("--clear=")
                or tok.startswith("--hold=")
                for tok in rest
            ):
                return "clear_hold"
            if any(tok == "--input" or tok.startswith("--input=") for tok in rest):
                return "input_wait"
            return "publish"
        if script == "portal_client.py":
            if any(tok in {"--list-surfaces", "surfaces", "discover"} for tok in rest):
                return "discovery"
            subcmd = _first_positional(rest)
            if subcmd in {"poll", "ack", "ask", "input", "wait"}:
                return "input_wait"
            if subcmd in {"clear", "hold", "detach"}:
                return "clear_hold"
            if subcmd in {"surfaces", "discover"}:
                return "discovery"
            return "publish"
        if script == "hud_pr.py":
            subcmd = _first_positional(rest)
            if subcmd in {"hold", "release"}:
                return "clear_hold"
            return "publish"
        if script == "hud_usage.py":
            return "publish"
    return None


def classify_tool_use(name: str, tool_input: Any) -> str | None:
    """Map a tool_use block to one of STAGES, or None if not HUD-related."""
    mcp_tool = _canonical_mcp_tool(name)
    if mcp_tool is not None:
        return HUD_MCP_STAGES[mcp_tool]

    inp = tool_input if isinstance(tool_input, dict) else {}
    if name == "Skill":
        skill = inp.get("skill")
        if isinstance(skill, str) and _matches_hud_skill_name(skill):
            return "skill_load"
        return None
    if name == "Read":
        file_path = inp.get("file_path") or inp.get("path")
        if isinstance(file_path, str) and _matches_hud_skill_path(file_path):
            return "skill_load"
        return None
    if name == "ToolSearch":
        query = inp.get("query")
        if isinstance(query, str) and HUD_TOOL_QUERY_RE.search(query):
            return "tools_list"
        return None
    if name == "Bash":
        command = inp.get("command")
        if isinstance(command, str):
            return _classify_bash_command(command)
        return None
    return None


def _extract_content_text(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts: list[str] = []
        for item in content:
            if isinstance(item, str):
                parts.append(item)
            elif isinstance(item, dict):
                if isinstance(item.get("text"), str):
                    parts.append(item["text"])
                elif isinstance(item.get("content"), str):
                    parts.append(item["content"])
                else:
                    parts.append(json.dumps(item, separators=(",", ":"), sort_keys=True))
        return "\n".join(parts)
    if content is None:
        return ""
    return json.dumps(content, separators=(",", ":"), sort_keys=True)


def _is_hud_skill_injection(text: str) -> bool:
    if "Base directory for this skill:" not in text:
        return False
    lower = text.lower()
    return any(skill in lower for skill in HUD_SKILL_NAMES)


def _format_timestamp(raw: str | None, fallback_mtime: float) -> str:
    if isinstance(raw, str) and raw.strip():
        candidate = raw.strip()
        try:
            dt = datetime.fromisoformat(candidate.replace("Z", "+00:00"))
            return dt.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        except ValueError:
            return candidate
    return datetime.fromtimestamp(fallback_mtime, tz=timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )


def _is_subagent_path(path: pathlib.Path) -> bool:
    return any(part.lower() == "subagents" for part in path.parts[:-1])


def _is_regular_file(path: pathlib.Path) -> bool:
    try:
        return path.is_file()
    except OSError:
        return False


def analyze_transcript(
    path: pathlib.Path, count_tokens: Callable[[str], int]
) -> dict[str, Any]:
    """Count HUD model-visible tokens by stage for a single JSONL transcript."""
    stages = {stage: 0 for stage in STAGES}
    calls = 0
    is_subagent = _is_subagent_path(path)
    session_id = path.stem
    first_timestamp: str | None = None
    tool_stages: dict[str, str] = {}
    seen_tool_uses: set[str] = set()
    seen_tool_results: set[str] = set()
    seen_tool_additions: set[str] = set()
    seen_skill_injections: set[tuple[str, str]] = set()

    try:
        mtime = path.stat().st_mtime
    except OSError:
        mtime = 0.0

    with path.open("r", encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(entry, dict):
                continue

            entry_type = entry.get("type")
            if entry_type is not None and entry_type not in CONVERSATION_ENTRY_TYPES:
                continue

            if not is_subagent and session_id == path.stem:
                raw_sid = entry.get("sessionId")
                if isinstance(raw_sid, str) and raw_sid.strip():
                    session_id = raw_sid.strip()
            if first_timestamp is None:
                raw_ts = entry.get("timestamp")
                if isinstance(raw_ts, str) and raw_ts.strip():
                    first_timestamp = raw_ts.strip()

            message = entry.get("message") if isinstance(entry.get("message"), dict) else entry
            is_user_entry = (entry_type == "user") or (
                entry_type is None and message.get("role") == "user"
            )
            raw_source_tool_id = entry.get("sourceToolUseID")
            source_tool_id = raw_source_tool_id if isinstance(raw_source_tool_id, str) else ""
            source_is_skill = bool(source_tool_id) and tool_stages.get(source_tool_id) == "skill_load"

            content = message.get("content")
            if not isinstance(content, list):
                if (
                    is_user_entry
                    and isinstance(content, str)
                    and (source_is_skill or _is_hud_skill_injection(content))
                ):
                    dedupe_key = (source_tool_id, content)
                    if dedupe_key not in seen_skill_injections:
                        seen_skill_injections.add(dedupe_key)
                        stages["skill_load"] += count_tokens(content)
                continue

            for block in content:
                if not isinstance(block, dict):
                    continue
                btype = block.get("type")
                if btype == "tool_use":
                    name = str(block.get("name", ""))
                    tool_input = block.get("input", {})
                    stage = classify_tool_use(name, tool_input)
                    if stage is None:
                        continue
                    tool_id = block.get("id")
                    if isinstance(tool_id, str) and tool_id:
                        if tool_id in seen_tool_uses:
                            continue
                        seen_tool_uses.add(tool_id)
                        tool_stages[tool_id] = stage
                    payload = f"{name}{json.dumps(tool_input, separators=(',', ':'), sort_keys=True)}"
                    stages[stage] += count_tokens(payload)
                    calls += 1
                elif btype == "tool_result":
                    tool_id = block.get("tool_use_id")
                    if not isinstance(tool_id, str) or tool_id not in tool_stages:
                        continue
                    if tool_id in seen_tool_results:
                        continue
                    seen_tool_results.add(tool_id)
                    stage = tool_stages[tool_id]
                    stages[stage] += count_tokens(_extract_content_text(block.get("content")))
                elif btype == "tool_addition":
                    tool = block.get("tool")
                    if not isinstance(tool, dict):
                        continue
                    tname = str(tool.get("name", ""))
                    if _canonical_mcp_tool(tname) is None or tname in seen_tool_additions:
                        continue
                    seen_tool_additions.add(tname)
                    stages["tools_list"] += count_tokens(
                        json.dumps(tool, separators=(",", ":"), sort_keys=True)
                    )
                elif btype == "text":
                    text = block.get("text")
                    if (
                        is_user_entry
                        and isinstance(text, str)
                        and (source_is_skill or _is_hud_skill_injection(text))
                    ):
                        dedupe_key = (source_tool_id, text)
                        if dedupe_key not in seen_skill_injections:
                            seen_skill_injections.add(dedupe_key)
                            stages["skill_load"] += count_tokens(text)

    total_hud = sum(stages.values())
    return {
        "session_id": session_id,
        "file": path.name,
        "timestamp": _format_timestamp(first_timestamp, mtime),
        "calls": calls,
        "stages": stages,
        "total_hud": total_hud,
    }


def _safe_mtime_ns(path: pathlib.Path) -> int:
    try:
        return path.stat().st_mtime_ns
    except OSError:
        return 0


def _scan_jsonl_dir(directory: pathlib.Path, *, include_subagents: bool) -> list[pathlib.Path]:
    found: list[pathlib.Path] = []
    try:
        candidates = directory.rglob("*.jsonl")
        for candidate in candidates:
            if not _is_regular_file(candidate):
                continue
            if not include_subagents and _is_subagent_path(candidate):
                continue
            found.append(candidate)
    except OSError:
        return found
    return found


def discover_transcripts(
    paths: list[pathlib.Path],
    root: pathlib.Path,
    last: int | None,
    *,
    include_subagents: bool = False,
) -> list[pathlib.Path]:
    """Collect JSONL transcript paths from explicit paths or --root."""
    if paths:
        collected: list[pathlib.Path] = []
        saw_directory = False
        for item in paths:
            expanded = item.expanduser()
            if not expanded.exists():
                raise FileNotFoundError(f"transcript path does not exist: {item}")
            if expanded.is_dir():
                saw_directory = True
                collected.extend(
                    _scan_jsonl_dir(expanded, include_subagents=include_subagents)
                )
            else:
                collected.append(expanded)
        if saw_directory or (last is not None and last > 0):
            collected.sort(key=lambda p: (_safe_mtime_ns(p), str(p)), reverse=True)
        if last is not None and last > 0:
            return collected[:last]
        return collected

    expanded_root = root.expanduser()
    if not expanded_root.exists():
        return []
    files = sorted(
        _scan_jsonl_dir(expanded_root, include_subagents=include_subagents),
        key=lambda p: (_safe_mtime_ns(p), str(p)),
        reverse=True,
    )
    limit = 10 if last is None else last
    return files[:limit] if limit > 0 else files


def summarize(sessions: list[dict[str, Any]]) -> dict[str, Any]:
    """Compute aggregate totals and averages across analyzed sessions."""
    totals = {stage: 0 for stage in STAGES}
    totals["total_hud"] = 0
    for session in sessions:
        for stage in STAGES:
            totals[stage] += session["stages"][stage]
        totals["total_hud"] += session["total_hud"]

    count = len(sessions)
    hud_sessions = [s for s in sessions if s["total_hud"] > 0]
    hud_count = len(hud_sessions)

    averages = {
        key: round(totals[key] / count, 1) if count else 0.0
        for key in (*STAGES, "total_hud")
    }
    hud_averages = {
        key: round(totals[key] / hud_count, 1) if hud_count else 0.0
        for key in (*STAGES, "total_hud")
    }
    return {
        "session_count": count,
        "hud_session_count": hud_count,
        "totals": totals,
        "averages": averages,
        "hud_averages": hud_averages,
    }


def _short_id(session_id: str, width: int = 16) -> str:
    if len(session_id) <= width:
        return session_id
    return session_id[: width - 1] + "…"


def format_table(report: dict[str, Any]) -> str:
    """Render a compact, aligned table for terminal output."""
    summary = report["summary"]
    sessions = report["sessions"]
    lines = [
        f"Tokenizer: {report['tokenizer']}",
        f"Sessions: {summary['session_count']} ({summary['hud_session_count']} with HUD activity)",
    ]
    if not sessions:
        lines.append("No transcripts found.")
        return "\n".join(lines)

    headers = (
        "Session",
        "Timestamp (UTC)",
        "Skill",
        "Tools",
        "Discov",
        "Publish",
        "Input",
        "Clear/Hold",
        "Total",
    )
    rows: list[tuple[str, ...]] = []
    for session in sessions:
        st = session["stages"]
        ts = session["timestamp"].replace("T", " ").rstrip("Z")[:16]
        rows.append(
            (
                _short_id(session["session_id"]),
                ts,
                f"{st['skill_load']:,}",
                f"{st['tools_list']:,}",
                f"{st['discovery']:,}",
                f"{st['publish']:,}",
                f"{st['input_wait']:,}",
                f"{st['clear_hold']:,}",
                f"{session['total_hud']:,}",
            )
        )

    def _agg_row(label: str, values: dict[str, Any], is_float: bool = False) -> tuple[str, ...]:
        fmt = (lambda v: f"{round(v):,}") if is_float else (lambda v: f"{v:,}")
        return (
            label,
            "",
            fmt(values["skill_load"]),
            fmt(values["tools_list"]),
            fmt(values["discovery"]),
            fmt(values["publish"]),
            fmt(values["input_wait"]),
            fmt(values["clear_hold"]),
            fmt(values["total_hud"]),
        )

    footer_rows = [
        _agg_row("TOTAL", summary["totals"]),
        _agg_row(f"AVERAGE ({summary['session_count']})", summary["averages"], is_float=True),
    ]
    if summary["hud_session_count"] > 0:
        footer_rows.append(
            _agg_row(
                f"AVG HUD ({summary['hud_session_count']})",
                summary["hud_averages"],
                is_float=True,
            )
        )

    widths = [
        max(len(headers[i]), *(len(r[i]) for r in (*rows, *footer_rows)))
        for i in range(len(headers))
    ]

    def _render(row: tuple[str, ...]) -> str:
        cells = [
            row[i].ljust(widths[i]) if i < 2 else row[i].rjust(widths[i])
            for i in range(len(row))
        ]
        return "  ".join(cells)

    sep = "  ".join("-" * w for w in widths)
    lines.extend(["", _render(headers), sep])
    lines.extend(_render(r) for r in rows)
    lines.append(sep)
    lines.extend(_render(r) for r in footer_rows)
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Count model-visible HUD tokens per session by stage from Claude Code JSONL transcripts."
    )
    parser.add_argument(
        "paths",
        nargs="*",
        type=pathlib.Path,
        help="Optional explicit JSONL files or directories to scan instead of --root.",
    )
    parser.add_argument(
        "--root",
        type=pathlib.Path,
        default=pathlib.Path("~/.claude/projects"),
        help="Transcript directory to scan recursively when no paths are given (default: ~/.claude/projects).",
    )
    parser.add_argument(
        "--last",
        type=int,
        default=None,
        help="Number of most recent transcripts to include (default: 10 for --root; 0 = all).",
    )
    parser.add_argument(
        "--only-hud",
        action="store_true",
        help="Include only sessions with non-zero HUD tokens.",
    )
    parser.add_argument(
        "--include-subagents",
        action="store_true",
        help="Include transcripts under subagents/ directories (excluded by default).",
    )
    parser.add_argument(
        "--approx",
        action="store_true",
        help="Force deterministic chars/4 approximation even if tiktoken is installed.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON instead of the text table.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.last is not None and args.last < 0:
        parser.error("--last must be >= 0")

    try:
        transcript_paths = discover_transcripts(
            args.paths,
            args.root,
            args.last,
            include_subagents=args.include_subagents,
        )
    except FileNotFoundError as exc:
        print(str(exc), file=sys.stderr)
        return 2

    explicit_files = {
        item.expanduser()
        for item in args.paths
        if not item.expanduser().is_dir()
    }

    tokenizer_label, count_tokens = make_tokenizer(approx=args.approx)
    sessions: list[dict[str, Any]] = []
    for path in transcript_paths:
        try:
            sessions.append(analyze_transcript(path, count_tokens))
        except OSError as exc:
            reason = exc.strerror or str(exc)
            if path in explicit_files:
                print(f"cannot read transcript {path.name}: {reason}", file=sys.stderr)
                return 2
            print(
                f"warning: skipping unreadable transcript {path.name}: {reason}",
                file=sys.stderr,
            )
    if args.only_hud:
        sessions = [s for s in sessions if s["total_hud"] > 0]

    report = {
        "tokenizer": tokenizer_label,
        "sessions": sessions,
        "summary": summarize(sessions),
    }
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(format_table(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
