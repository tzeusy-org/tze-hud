---
name: hud-projection
description: >-
  Use when an already-running LLM session should project itself onto the HUD,
  attach to a text-stream portal, publish live output, consume HUD input, or
  detach. Trigger phrases include project this session to the HUD, attach this
  agent to HUD, and check HUD input. Not for terminal capture, process hosting,
  or one-shot zone publishing.
compatibility: >-
  Requires the tze_hud windowed runtime with MCP enabled and this host paired
  (PSK file under ~/.config/tze-hud). The agent's `allow` list must include
  `portal`.
metadata:
  owner: tze
  authors:
    - tze
    - OpenAI Codex
  status: active
  last_reviewed: "2026-12-09"
---

# HUD Projection

Publish output to `portal:<id>`; the human replies in its composer. Portals are
keyed by your agent identity (the PSK):
no call carries a token.

Tokens are model-visible cost (canonical flow: 137; `docs/api.md` Token
budgets). Detail: [full guide](references/guide.md).

| Intent | Call | Tokens |
|---|---|--:|
| Attach + publish | `hud_publish {"surface":"portal:<id>","content":"Working on it","status":"active"}` | 58 |
| Ask + wait (≤50 s) | `hud_publish {"surface":"portal:<id>","content":"Ship it?","expects_reply":true,"wait_ms":30000}` | 73 |
| Collect replies | `hud_input {"wait_ms":30000}` | 43 |
| ACK (+ optional `wait_ms`) | `hud_input {"ack":["i7"]}` | 20 |
| Hold while quiet | `"ttl_ms":600000` on publish, or `hud_hold {"surface":"portal:<id>","ttl_ms":600000}` | — |
| Detach | `hud_clear {"surface":"portal:<id>"}` | 16 |
| Longer wait | `scripts/portal_client.py poll --wait-ms 30000 --rounds 120 --ack` in background ([waiting](references/guide.md#waiting-for-a-human-reply)) | 0 |
| Card ask, keep working | `scripts/portal_client.py ask --title … --action Ship=ship` in background ([background ask](references/background-ask.md)) | 0 |

## Routing

- Cards/status/widgets → [th-hud-publish](../th-hud-publish/SKILL.md).
- Pairing, `HUD_HOST`, stdio adapter → [connect](references/guide.md#connect), [MCP client](references/guide.md#mcp-client).
- No MCP tools → [deterministic client](references/guide.md#deterministic-client).
- Mirror (`TZE_HUD_MIRROR=1`) → [Claude Code hooks](references/claude-code-hooks.md); usage → [usage](references/claude-code-usage.md).
- Windows **Go to** and window titles → [full guide](references/guide.md); wiring → [MCP facade](references/mcp-facade.md).

## Rules

- Opt-in only: not PTY, tmux, shell or terminal capture.
- `content` appends: send only new text; same `key` replaces that line.
- Put long reports on a reading page and publish
  its link; markdown/bare `https://` links click, selection/copy stay local.
- `wait_ms` (with `expects_reply`) returns `"reply"` consumed (no ACK); `pending_input > 0` means an older reply waits (poll `hud_input`). Older HUDs refuse portal `wait_ms`: drop it and poll.
- Check `unread:N` before notifying. ACK each handled input once (unacked repeats).
- Never run a background waiter and model polling at once.
- Idle portals degrade after 30 s and reclaim 30 s later; after `reattached` or restart, republish context.
- Never publish secrets. Errors are `{code,hint}`: follow the hint (`NOT_ALLOWED`: another of your sessions owns this id → pick another id; `allow` lacks `portal` → ask user).
