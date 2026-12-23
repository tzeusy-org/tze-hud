---
name: th-hud-publish
description: Publish notifications, text, status, colors, or widget params to tze_hud over MCP ("show on my HUD", "notify when tests finish", "ask on screen"). Use hud-projection for portals.
metadata:
  owner: tze
  authors:
    - Claude
    - OpenAI Codex
  status: active
  last_reviewed: "2026-12-23"
---

# HUD Publish

[full guide](references/guide.md) · budgets in `docs/api.md`.

| Intent | Call | Tokens |
|---|---|--:|
| Discover | `hud_surfaces {}` (`widget:`/`dock:`/custom) | 148 |
| Notify | `hud_publish {"surface":"zone:notification-area","content":{"title":"Tests","body":"Passed","urgency":0},"key":"tests","ttl_ms":10000}` | 39 |
| Text / color | `"Build passed"` or `{"r":0.1,"g":0.2,"b":0.3,"a":1}` | — |
| Ask + wait | `actions:[{"label":"Run"}]`, top-level `"wait_ms":30000`, `"ttl_ms":30000` | 65 |
| Extras | `{"label":"Other…","reply":"<id>"}`; `content.progress` 0–1; `{"label":"Copy","copy":"…"}`; `{"label":"PR","url":"https://…"}` | — |
| Widget / dock | `hud_publish {"surface":"widget:<name>","params":{…}}` or `dock:progress-bar` | 22 |
| Status | `{"entries":{"<session>":"testing"}}` with `key` | — |
| Extend | republish its `key`; `hud_hold {"surface"…}` extends every card | — |
| Input / clear | `hud_input {"wait_ms":30000}`, `{"ack":["<id>"]}`; `hud_clear {"surface":"zone:notification-area","key":"tests"}` | 114 |

## Recipes
- [Review then decide](references/formulas.md#review-then-decide): link first, label-only answers, review TTL (81 tok)
- [Dead-man card](references/formulas.md#dead-man-card): delayed keyed stall alarm (53/push, 22 clear)
- [Run tile](references/formulas.md#run-tile): `elapsed` widget if listed, clear + outcome (32+15+50 tok)

## Anatomy
| Surface | On screen |
|---|---|
| Notification | Title+body, progress, ×; ≤4 buttons; urgency 0–3; questions first |
| Text / Status | Centered pill / key-value pill |
| Gauge / Progress | Ring or bar: label, %, severity |
| Countdown / Elapsed | Label, severity, live clock (↓/↑) |
| Portal | Transcript, reply box, links |

## Routing & Rules
- Publish fixed zones directly (`ZONE_NOT_FOUND` lists names); discover `widget:`/`dock:`/custom first. Use `dock:<type>` (no `key`) for standing progress/timers; never commandeer `widget:`. Prefer cards & dock ([AGENTS.md](../../../AGENTS.md)).
- Portals → [hud-projection](../hud-projection/SKILL.md); Windows/logs → [user-test](../user-test/SKILL.md); no tools → [connect](references/connection.md)/[CLI](references/guide.md#cli-fallback); unreachable → continue in chat.
- Offer buttons only when this session will consume them. At most four actions (1 reply); scoped MCP label-only actions require `ttl_ms<=wait_ms` or per-question `key` (unscoped CLI/gRPC need `callback_id`; see guide). Answered `wait_ms` (cards or portals with `expects_reply:true`, ≤50 s) needs no ACK; timeout/`gone`/dismiss is not consent.
- **Recurring:** for repeated reversible asks this task, add last action Always <choice>; apply until task end, note once in chat, persist nothing. Never for deletes, pushes, merges, publishes, sends, deploys, secrets, spend, or confirm-each-time actions.
- ACK each `hud_input` id once; no keyless `hud_clear` on shared zones; finite `ttl_ms`, no heartbeats.
- On `clipped`, shorten/link; `displaced`, republish if needed. Follow `{code,hint}`: stop on `NOT_ALLOWED`; `SAFE_MODE_ACTIVE` stops mutating (polling still works).
