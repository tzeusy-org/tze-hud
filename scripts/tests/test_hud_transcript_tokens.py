"""Unit tests for scripts/hud_transcript_tokens.py using purely synthetic fixtures."""

from __future__ import annotations

import builtins
import importlib.util
import json
import os
import pathlib
import sys
import types
from unittest import mock

import pytest


SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "hud_transcript_tokens.py"
SPEC = importlib.util.spec_from_file_location("hud_transcript_tokens", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
meter = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(meter)


def _write_jsonl(path: pathlib.Path, records: list[object]) -> pathlib.Path:
    lines = [
        rec if isinstance(rec, str) else json.dumps(rec, separators=(",", ":"))
        for rec in records
    ]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


def _assistant_tool_use(
    tool_id: str,
    name: str,
    tool_input: dict[str, object],
    *,
    session_id: str = "sess-alpha",
    timestamp: str = "2026-12-09T10:00:00Z",
    entry_type: str = "assistant",
) -> dict[str, object]:
    return {
        "type": entry_type,
        "sessionId": session_id,
        "timestamp": timestamp,
        "message": {
            "role": "assistant",
            "content": [
                {
                    "type": "tool_use",
                    "id": tool_id,
                    "name": name,
                    "input": tool_input,
                }
            ],
        },
    }


def _user_tool_result(
    tool_id: str,
    content: object,
    *,
    session_id: str = "sess-alpha",
    timestamp: str = "2026-12-09T10:00:01Z",
    entry_type: str = "user",
) -> dict[str, object]:
    return {
        "type": entry_type,
        "sessionId": session_id,
        "timestamp": timestamp,
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "tool_result",
                    "tool_use_id": tool_id,
                    "content": content,
                }
            ],
        },
    }


def test_classifies_all_stages_deduplicates_and_ignores_non_hud(tmp_path: pathlib.Path) -> None:
    skill_body = "Base directory for this skill: /repo/.claude/skills/th-hud-publish\n" + ("x" * 400)
    records: list[object] = [
        "{not valid json",
        _assistant_tool_use("tu_skill", "Skill", {"skill": "th-hud-publish"}),
        _user_tool_result("tu_skill", "Launching skill: th-hud-publish"),
        {
            "type": "user",
            "sessionId": "sess-alpha",
            "isMeta": True,
            "sourceToolUseID": "tu_skill",
            "message": {"role": "user", "content": [{"type": "text", "text": skill_body}]},
        },
        # Duplicate isMeta skill injection must not be double-counted, and an
        # assistant message quoting the marker must not inflate skill_load.
        {
            "type": "user",
            "sessionId": "sess-alpha",
            "isMeta": True,
            "sourceToolUseID": "tu_skill",
            "message": {"role": "user", "content": [{"type": "text", "text": skill_body}]},
        },
        {
            "type": "assistant",
            "sessionId": "sess-alpha",
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "text",
                        "text": "Quoting: Base directory for this skill: /repo/.claude/skills/th-hud-publish " + ("z" * 400),
                    }
                ],
            },
        },
        _assistant_tool_use(
            "tu_read_skill",
            "Read",
            {"file_path": "/repo/.claude/skills/hud-projection/SKILL.md"},
        ),
        _user_tool_result("tu_read_skill", [{"type": "text", "text": "y" * 200}]),
        _assistant_tool_use("tu_search", "ToolSearch", {"query": "select:mcp__tze-hud__hud_publish"}),
        _user_tool_result("tu_search", "hud_publish schema text " + ("s" * 160)),
        {
            "type": "system",
            "message": {
                "role": "system",
                "content": [
                    {
                        "type": "tool_addition",
                        "tool": {"name": "mcp__tze-hud__hud_surfaces", "description": "List surfaces"},
                    },
                    {
                        "type": "tool_addition",
                        "tool": {"name": "mcp__tze-hud__hud_surfaces", "description": "Duplicate ignored"},
                    },
                ],
            },
        },
        _assistant_tool_use("tu_disc", "mcp__tze-hud__hud_surfaces", {}),
        _user_tool_result("tu_disc", '{"surfaces":[{"s":"zone:notification-area"}]}'),
        # Duplicate trace blob must NOT be double-counted.
        _assistant_tool_use(
            "tu_disc", "mcp__tze-hud__hud_surfaces", {}, entry_type="api-request-blob"
        ),
        _assistant_tool_use(
            "tu_pub",
            "mcp__tze-hud__hud_publish",
            {"surface": "zone:notification-area", "content": {"body": "Tests passed"}},
        ),
        _user_tool_result("tu_pub", '{"ok":true,"expires_in_ms":60000}'),
        _assistant_tool_use("tu_in", "mcp__tze-hud__hud_input", {"wait_ms": 30000}),
        _user_tool_result("tu_in", '{"items":[{"id":"i1","action":"Ship"}],"remaining":0}'),
        _assistant_tool_use("tu_hold", "mcp__tze-hud__hud_hold", {"surface": "portal:demo", "ttl_ms": 60000}),
        _user_tool_result("tu_hold", '{"ok":true,"expires_in_ms":60000}'),
        _assistant_tool_use("tu_clr", "mcp__tze-hud__hud_clear", {"surface": "portal:demo"}),
        _user_tool_result("tu_clr", '{"ok":true}'),
        # Non-HUD calls must not be counted.
        _assistant_tool_use("tu_other_read", "Read", {"file_path": "/repo/README.md"}),
        _user_tool_result("tu_other_read", "readme body " * 50),
        _assistant_tool_use(
            "tu_other_bash", "Bash", {"command": "git diff .claude/skills/hud-projection/scripts/portal_client.py"}
        ),
        _user_tool_result("tu_other_bash", "diff output " * 50),
    ]
    transcript = _write_jsonl(tmp_path / "sess-alpha.jsonl", records)

    result = meter.analyze_transcript(transcript, meter.approx_token_count)
    stages = result["stages"]
    assert result["session_id"] == "sess-alpha"
    assert result["timestamp"] == "2026-12-09T10:00:00Z"
    assert result["calls"] == 8
    for stage in meter.STAGES:
        assert stages[stage] > 0, f"expected positive tokens for {stage}"
    assert result["total_hud"] == sum(stages.values())
    # Exact skill_load excludes the assistant quote and deduplicates the repeated isMeta entry.
    expected_skill_load = (
        meter.approx_token_count('Skill{"skill":"th-hud-publish"}')
        + meter.approx_token_count("Launching skill: th-hud-publish")
        + meter.approx_token_count(skill_body)
        + meter.approx_token_count('Read{"file_path":"/repo/.claude/skills/hud-projection/SKILL.md"}')
        + meter.approx_token_count("y" * 200)
    )
    assert stages["skill_load"] == expected_skill_load

    # Confirm deduplication: adding a repeated assistant block with the same id keeps totals identical.
    records.append(_assistant_tool_use("tu_pub", "mcp__tze-hud__hud_publish", {"surface": "zone:notification-area"}))
    records.append(_user_tool_result("tu_pub", '{"ok":true}'))
    transcript_dup = _write_jsonl(tmp_path / "sess-dup.jsonl", records)
    assert meter.analyze_transcript(transcript_dup, meter.approx_token_count)["total_hud"] == result["total_hud"]


@pytest.mark.parametrize(
    ("command", "expected"),
    [
        ("python3 .claude/skills/th-hud-publish/scripts/publish.py --list-surfaces", "discovery"),
        ("python3 .claude/skills/th-hud-publish/scripts/publish.py --zone notification-area --body ok", "publish"),
        ("python3 .claude/skills/th-hud-publish/scripts/publish.py --clear --surface zone:notification-area", "clear_hold"),
        ("python3 .claude/skills/th-hud-publish/scripts/publish.py --hold --surface zone:notification-area --ttl-ms 60000", "clear_hold"),
        ("python3 .claude/skills/th-hud-publish/scripts/publish.py --input --wait-ms 30000", "input_wait"),
        ("uv run --python 3.11 .claude/skills/hud-projection/scripts/portal_client.py surfaces", "discovery"),
        ("HUD_HOST=example.test python3 portal_client.py --host example.test poll --wait-ms 30000 --ack", "input_wait"),
        ("python3 portal_client.py ask --title Ship --action Yes=yes", "input_wait"),
        ("python3 portal_client.py ack --input-id i7", "input_wait"),
        ("python3 portal_client.py publish --id demo --text hello", "publish"),
        ("python3 portal_client.py hold --id demo --ttl-ms 60000", "clear_hold"),
        ("python3 portal_client.py clear --id demo", "clear_hold"),
        ("python3 .claude/skills/hud-projection/scripts/hud_pr.py hold 42", "clear_hold"),
        ("python3 .claude/skills/hud-projection/scripts/hud_pr.py release 42", "clear_hold"),
        ("python3 .claude/skills/hud-projection/scripts/hud_pr.py status 42", "publish"),
        ("python3 .claude/skills/hud-projection/scripts/hud_usage.py", "publish"),
        ("timeout 30 python3 portal_client.py poll --wait-ms 15000", "input_wait"),
        ("timeout -k 5 30 python3 publish.py --clear", "clear_hold"),
        ("timeout -s TERM 15s env HUD_HOST=example.test python3 hud_pr.py hold 7", "clear_hold"),
        ("git status && rg portal_client.py scripts/", None),
        ("pytest scripts/tests/test_hud_transcript_tokens.py -q", None),
    ],
)
def test_classifies_bash_cli_scripts(command: str, expected: str | None) -> None:
    assert meter.classify_tool_use("Bash", {"command": command}) == expected


def test_cli_table_json_last_only_hud_and_missing_paths(
    tmp_path: pathlib.Path, capsys: pytest.CaptureFixture[str]
) -> None:
    proj = tmp_path / "project-a"
    proj.mkdir()
    oldest = _write_jsonl(
        proj / "sess-oldest.jsonl",
        [
            _assistant_tool_use(
                "t1", "mcp__tze-hud__hud_surfaces", {}, session_id="sess-oldest", timestamp="2026-12-07T08:00:00Z"
            ),
            _user_tool_result("t1", '{"surfaces":[]}', session_id="sess-oldest"),
        ],
    )
    middle = _write_jsonl(
        proj / "sess-quiet.jsonl",
        [
            _assistant_tool_use(
                "t2", "Read", {"file_path": "/repo/Cargo.toml"}, session_id="sess-quiet", timestamp="2026-12-08T09:00:00Z"
            ),
            _user_tool_result("t2", "[workspace]", session_id="sess-quiet"),
        ],
    )
    newest = _write_jsonl(
        proj / "sess-newest.jsonl",
        [
            _assistant_tool_use(
                "t3",
                "mcp__tze-hud__hud_publish",
                {"surface": "zone:notification-area", "content": {"body": "Done"}},
                session_id="sess-newest",
                timestamp="2026-12-09T11:00:00Z",
            ),
            _user_tool_result("t3", '{"ok":true}', session_id="sess-newest"),
        ],
    )
    os.utime(oldest, (1_700_000_100, 1_700_000_100))
    os.utime(middle, (1_700_000_200, 1_700_000_200))
    os.utime(newest, (1_700_000_300, 1_700_000_300))

    # --last 2 picks newest + quiet in descending mtime order.
    assert meter.main(["--root", str(tmp_path), "--last", "2", "--approx", "--json"]) == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["tokenizer"] == "approx:chars/4"
    assert [s["session_id"] for s in payload["sessions"]] == ["sess-newest", "sess-quiet"]
    assert payload["summary"]["session_count"] == 2
    assert payload["summary"]["hud_session_count"] == 1
    assert payload["summary"]["hud_averages"]["total_hud"] == float(payload["sessions"][0]["total_hud"])

    # --only-hud filters out zero-HUD sessions and table output renders cleanly.
    assert meter.main(["--root", str(tmp_path), "--last", "0", "--only-hud", "--approx"]) == 0
    table = capsys.readouterr().out
    assert "sess-newest" in table
    assert "sess-oldest" in table
    assert "sess-quiet" not in table
    assert "TOTAL" in table

    # Missing --root exits 0 cleanly; missing explicit path exits 2 with stderr message.
    assert meter.main(["--root", str(tmp_path / "does-not-exist"), "--approx", "--json"]) == 0
    empty_payload = json.loads(capsys.readouterr().out)
    assert empty_payload["sessions"] == []
    assert empty_payload["summary"]["session_count"] == 0

    assert meter.main([str(tmp_path / "missing.jsonl")]) == 2
    assert "does not exist" in capsys.readouterr().err


def test_filesystem_edge_cases_subagents_and_multi_dir_last(
    tmp_path: pathlib.Path, capsys: pytest.CaptureFixture[str]
) -> None:
    dir_a = tmp_path / "dir-a"
    dir_b = tmp_path / "dir-b"
    sub_dir = dir_a / "subagents"
    dir_a.mkdir()
    dir_b.mkdir()
    sub_dir.mkdir()

    # Valid sessions across two dirs with interleaved mtimes.
    a_old = _write_jsonl(
        dir_a / "a-old.jsonl",
        [_assistant_tool_use("t1", "mcp__tze-hud__hud_surfaces", {}, session_id="sess-a-old")],
    )
    b_new = _write_jsonl(
        dir_b / "b-new.jsonl",
        [_assistant_tool_use("t2", "mcp__tze-hud__hud_surfaces", {}, session_id="sess-b-new")],
    )
    a_mid = _write_jsonl(
        dir_a / "a-mid.jsonl",
        [_assistant_tool_use("t3", "mcp__tze-hud__hud_surfaces", {}, session_id="sess-a-mid")],
    )
    sub_file = _write_jsonl(
        sub_dir / "agent-worker-1.jsonl",
        [_assistant_tool_use("t4", "mcp__tze-hud__hud_surfaces", {}, session_id="sess-a-mid")],
    )
    os.utime(a_old, (1_700_000_100, 1_700_000_100))
    os.utime(a_mid, (1_700_000_200, 1_700_000_200))
    os.utime(b_new, (1_700_000_300, 1_700_000_300))
    os.utime(sub_file, (1_700_000_400, 1_700_000_400))

    # Broken symlink and directory named *.jsonl must be skipped cleanly.
    (dir_a / "broken.jsonl").symlink_to(dir_a / "nonexistent.jsonl")
    (dir_a / "fake-dir.jsonl").mkdir()

    # Unreadable file under dir scan warns & skips; explicit unreadable file exits 2.
    unreadable = _write_jsonl(
        dir_a / "locked.jsonl",
        [_assistant_tool_use("t5", "mcp__tze-hud__hud_surfaces", {}, session_id="sess-locked")],
    )
    os.utime(unreadable, (1_700_000_500, 1_700_000_500))
    os.chmod(unreadable, 0o000)
    try:
        # Multi-dir + --last 2 sorts globally across dir_a & dir_b, skips broken/dir/subagent/unreadable.
        assert meter.main([str(dir_a), str(dir_b), "--last", "3", "--approx", "--json"]) == 0
        captured = capsys.readouterr()
        if os.geteuid() != 0:
            assert "skipping unreadable transcript locked.jsonl" in captured.err
        payload = json.loads(captured.out)
        expected_ids = (
            ["sess-b-new", "sess-a-mid"]
            if os.geteuid() != 0
            else ["sess-locked", "sess-b-new", "sess-a-mid"]
        )
        assert [s["session_id"] for s in payload["sessions"]] == expected_ids

        if os.geteuid() != 0:
            assert meter.main([str(unreadable), "--approx", "--json"]) == 2
            assert "cannot read transcript locked.jsonl" in capsys.readouterr().err
    finally:
        os.chmod(unreadable, 0o644)

    # --include-subagents includes subagent file with its distinct path.stem session_id.
    assert meter.main(["--root", str(dir_a), "--last", "0", "--include-subagents", "--approx", "--json"]) == 0
    sub_payload = json.loads(capsys.readouterr().out)
    ids = [s["session_id"] for s in sub_payload["sessions"]]
    assert "agent-worker-1" in ids
    assert ids.count("sess-a-mid") == 1


def test_tokenizer_fallback_and_tiktoken_integration() -> None:
    label, fn = meter.make_tokenizer(approx=True)
    assert label == "approx:chars/4"
    assert fn("") == 0
    assert fn("ok") == 1
    assert fn("a" * 40) == 10

    real_import = builtins.__import__

    def _missing_tiktoken(name: str, *args: object, **kwargs: object) -> object:
        if name == "tiktoken":
            raise ImportError("no tiktoken")
        return real_import(name, *args, **kwargs)

    with mock.patch.object(builtins, "__import__", side_effect=_missing_tiktoken):
        fb_label, fb_fn = meter.make_tokenizer(approx=False)
    assert "tiktoken unavailable" in fb_label
    assert fb_fn("a" * 20) == 5

    fake_tiktoken = types.ModuleType("tiktoken")

    class _FakeEncoding:
        def encode(self, text: str, disallowed_special: tuple[str, ...] = ()) -> list[int]:
            assert disallowed_special == ()
            return [1] * len(text.split())

    fake_tiktoken.get_encoding = lambda name: _FakeEncoding() if name == "o200k_base" else None  # type: ignore[attr-defined]
    with mock.patch.dict(sys.modules, {"tiktoken": fake_tiktoken}):
        tk_label, tk_fn = meter.make_tokenizer(approx=False)
    assert tk_label == "o200k_base"
    assert tk_fn("one two three") == 3
    assert tk_fn("") == 0
