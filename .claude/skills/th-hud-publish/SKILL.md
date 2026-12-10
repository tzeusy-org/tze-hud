---
name: th-hud-publish
description: Publish notifications, text, status, colors, or widget params to tze_hud over MCP ("show on my HUD", "notify when tests finish", "ask on screen"). Use hud-projection for portals.
metadata:
  owner: tze
  authors:
    - Claude
    - OpenAI Codex
  status: active
  last_reviewed: "2026-12-10"
---

# HUD Publish

One call per intent ([full guide](references/guide.md), budgets in `docs/api.md`).

| Intent | Call | Tokens |
|---|---|--:|
| Discover | `hud_surfaces {}` | 126 |
| Notify | `hud_publish {"surface":"zone:notification-area","content":{"title":"Tests","body":"Passed","urgency":0},"key":"<session>:tests","ttl_ms":10000}` | 39 |
| Text / color | `"Build passed"` or `{"r":0.1,"g":0.2,"b":0.3,"a":1}` | — |
| Ask + wait | `actions:[{"label":"Run","callback_id":"<session>:q1:run"}]`, top-level `"wait_ms":30000` | 77 |
| Extras | `{"label":"Other…","reply":"<id>"}`; `content.progress` 0–1; `{"label":"Copy","copy":"…"}`; `{"label":"PR","url":"https://…"}` | — |
| Widget / dock | `hud_publish {"surface":"widget:<name>","params":{…}}` or `dock:progress-bar` | 22 |
| Status | `{"entries":{"<session>":"testing"}}` with `key` | — |
| Extend | republish its `key`; `hud_hold {"surface"…}` extends every card | — |
| Input / clear | `hud_input {"wait_ms":30000}`, `{"ack":["<id>"]}`; `hud_clear {"surface":"zone:notification-area","key":"<session>:tests"}` | 114 |

## Recipes
- [Review then decide](references/formulas.md#review-then-decide): link first, label-only answers, review `ttl_ms`, `wait_ms` (81 tok)
- [Dead-man card](references/formulas.md#dead-man-card): delayed keyed stall alarm replaced each checkpoint (53/push, 22 clear)
- [Run tile](references/formulas.md#run-tile): `elapsed` widget (if listed), then clear + outcome (32+15+50 tok)

## Anatomy
| Surface | On screen |
|---|---|
| Notification | 1 title + 1 body line, optional progress, × dismisses; ≤4 buttons (1st safe filled); urgency 0 quieter/1 normal/2 caution/3 error; questions on top |
| Text | Centered pill; wraps, clips/ellipsizes |
| Status bar | Key/value pill, dividers, ellipsis |
| Gauge / progress | Ring/bar: label, %, severity |
| Countdown / elapsed | Label, severity, live clock (↓/↑) |
| Portal | Transcript, reply box, clickable links |

## Routing & Rules
- Discover first; `dock:<type>` (no `key`) for standing progress/countdowns, never commandeer `widget:`. Status-bar pill accepted; default portal held; prefer finite cards & dock ([AGENTS.md](../../../AGENTS.md)).
- Portals → [hud-projection](../hud-projection/SKILL.md); Windows/logs → [user-test](../user-test/SKILL.md); no tools → [connect](references/connection.md)/[CLI](references/guide.md#cli-fallback); unreachable → continue in chat.
- Offer buttons only when this session will consume them. At most four actions (1 reply); answered `wait_ms` needs no ACK; timeout/`gone`/dismiss is not consent.
- **Recurring question:** if you will ask the same reversible question again this task, add a last action Always <choice>. After that press, apply the choice without asking until the task ends, say so once in chat, and persist nothing. Never offer it for deletes, pushes, merges, publishes, sends, deploys, secrets, spend, or anything your instructions say to confirm each time.
- ACK each `hud_input` id once; no keyless `hud_clear` on shared zones; finite `ttl_ms`, no heartbeats.
- On `clipped`, shorten/link out; `displaced`, republish if needed. Follow `{code,hint}`: stop on `NOT_ALLOWED`; `SAFE_MODE_ACTIVE` stops mutating (polling still works).
