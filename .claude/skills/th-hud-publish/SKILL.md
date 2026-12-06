---
name: th-hud-publish
description: Publish notifications, short text, status entries, colors, or typed widget parameters to a paired tze_hud display over MCP. Use for "show this on my HUD", "notify me when tests finish", or "ask me on screen". For session transcripts and portal replies, use hud-projection.
metadata:
  owner: tze
  authors:
    - Claude
    - OpenAI Codex
  status: active
  last_reviewed: "2026-11-28"
---

# HUD Publish

One call per intent. Tokens are each canonical flow's model-visible cost
(`docs/api.md`); keys and ids add a few. Detail: [full guide](references/guide.md).

| Intent | Call | Tokens (flow) |
|---|---|--:|
| What can I use? | `hud_surfaces {}` | 126 (discover) |
| Notify | `hud_publish {"surface":"zone:notification-area","content":{"title":"Tests","body":"Passed","urgency":0},"key":"<session>:tests","ttl_ms":10000}` | 39 (zone_publish) |
| Text, color | `content` is `"Build passed"`, or `{"r":0.05,"g":0.1,"b":0.2,"a":1.0}` on a color zone | — |
| Ask, wait for the answer | `content.actions:[{"label":"Run","callback_id":"<session>:q1:run"},…]` plus top-level `"wait_ms":30000` | 77 (notification_choice_wait) |
| Typed answer | an action `{"label":"Other…","reply":"<session>:q1:other"}` | — |
| Progress, copy, link | `content.progress` 0–1; action `{"label":"Copy","copy":"…"}`; action `{"label":"PR","url":"https://…"}` | — |
| Widget / dock | `hud_publish {"surface":"widget:<name>","params":{…}}` or `"surface":"dock:progress-bar"` | 22 (widget_publish) |
| Status entry | `{"entries":{"<session>":"testing"}}` on a status bar, with a `key` | — |
| Extend one card | republish its `key`. `hud_hold {"surface"…}` extends every card this agent holds there | — |
| Collect input | `hud_input {"wait_ms":30000}`, then `hud_input {"ack":["<id>"]}` | 114 (notification_choice) |
| Remove my card | `hud_clear {"surface":"zone:notification-area","key":"<session>:tests"}` | — |

## Routing

- Discover first. Use your session's `dock:<type>` (no `key`) for standing
  progress or countdowns; never commandeer an owner-placed `widget:`.
- Dock vs card progress: the dock bar is this session's standing indicator; a
  card's progress belongs to a message to notice now.
- Cards stay brief (one milestone or question); link chat/PR for depth.
- Transcripts, portal, replies → [hud-projection](../hud-projection/SKILL.md).
- Screenshots, logs, updates, Windows → [user-test](../user-test/SKILL.md).
- Tools absent → [connection](references/connection.md) or
  [CLI fallback](references/guide.md#cli-fallback) (`scripts/publish.py`).
- HUD unreachable → continue in chat; say so once.
- Rules in [AGENTS.md](../../../AGENTS.md) win; prefer finite notifications.

## Rules

- Offer buttons only when this session will consume the answer.
- At most four actions per card (at most one reply); callback ids name
  session, question and generation.
- Answered `wait_ms` consumes its action (don't ACK). `gone`, timeout or
  dismiss is not consent.
- ACK each `hud_input` id once; validate generation even after expiry.
- Never send a keyless `hud_clear` on a shared zone (clears all your content).
- Set finite `ttl_ms`; no heartbeats, empty polls, or blind retries.
- On `clipped`, shorten and republish or link out; on `displaced`, republish
  only if still needed.
- Follow `{code,hint}`: rediscover missing names; stop on `NOT_ALLOWED`; on
  `SAFE_MODE_ACTIVE`, stop mutating; polling still works.
