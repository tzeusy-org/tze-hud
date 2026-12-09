---
name: th-hud-publish
description: Publish notifications, short text, status entries, colors, or typed widget parameters to a paired tze_hud display over MCP. Use for "show this on my HUD", "notify me when tests finish", or "ask me on screen". For session transcripts and portal replies, use hud-projection.
metadata:
  owner: tze
  authors:
    - Claude
    - OpenAI Codex
  status: active
  last_reviewed: "2026-12-09"
---

# HUD Publish

One call per intent ([full guide](references/guide.md), budgets in `docs/api.md`).

| Intent | Call | Tokens |
|---|---|--:|
| Discover | `hud_surfaces {}` | 126 |
| Notify | `hud_publish {"surface":"zone:notification-area","content":{"title":"Tests","body":"Passed","urgency":0},"key":"<session>:tests","ttl_ms":10000}` | 39 |
| Text / color | `"Build passed"` or `{"r":0.05,"g":0.1,"b":0.2,"a":1.0}` | — |
| Ask + wait | `actions:[{"label":"Run","callback_id":"<session>:q1:run"}]`, top-level `"wait_ms":30000` | 77 |
| Extras | `{"label":"Other…","reply":"<id>"}`; `content.progress` 0–1; `{"label":"Copy","copy":"…"}`; `{"label":"PR","url":"https://…"}` | — |
| Widget / dock | `hud_publish {"surface":"widget:<name>","params":{…}}` or `dock:progress-bar` | 22 |
| Status | `{"entries":{"<session>":"testing"}}` with `key` | — |
| Extend | republish its `key`; `hud_hold {"surface"…}` extends every card | — |
| Input / clear | `hud_input {"wait_ms":30000}`, `{"ack":["<id>"]}`; `hud_clear {"surface":"zone:notification-area","key":"<session>:tests"}` | 114 |

## Recipes
- [Review then decide](references/formulas.md#review-then-decide): link first, label-only answers, review `ttl_ms`, `wait_ms` (81 tok)
- [Dead-man card](references/formulas.md#dead-man-card): delayed keyed stall alarm replaced each checkpoint (53/push, 22 clear)
- [Run tile](references/formulas.md#run-tile): `elapsed` widget (only if discovered), then clear + outcome card (32+15+50 tok)

## Anatomy
| Surface | On screen |
|---|---|
| Notification | 1 title line, 1 body line, optional progress, × dismisses; <=4 buttons in a row or stacked (first non-destructive filled); urgency 0 quieter/1 normal/2 caution/3 error; questions stay on top |
| Text zone | Centered pill; wraps, clips/ellipsizes |
| Status bar | Key/value pill with dividers and ellipsis |
| Gauge / progress | Ring or bar with label, percent, severity |
| Countdown / elapsed | Label, severity, live clock (down/up) |
| Portal | Scrolling transcript, reply box, clickable links |

## Routing & Rules
- Discover first; use `dock:<type>` (no `key`) for standing progress/countdowns, never commandeer `widget:`.
- Status: status-bar pill accepted (2026-11-29); default portal held (2026-11-04); prefer finite cards & dock ([AGENTS.md](../../../AGENTS.md)).
- Portals → [hud-projection](../hud-projection/SKILL.md); Windows/logs → [user-test](../user-test/SKILL.md); no tools → [connect](references/connection.md) / [CLI](references/guide.md#cli-fallback); unreachable → continue in chat.
- Offer buttons only when this session will consume them. At most four actions (1 reply); answered `wait_ms` needs no ACK; timeout/`gone`/dismiss is not consent.
- ACK each `hud_input` id once. Never keyless `hud_clear` on shared zones. Finite `ttl_ms`; no heartbeats.
- On `clipped`, shorten/link out; on `displaced`, republish if needed. Follow `{code,hint}`: stop on `NOT_ALLOWED`; on `SAFE_MODE_ACTIVE`, stop mutating (polling still works).
