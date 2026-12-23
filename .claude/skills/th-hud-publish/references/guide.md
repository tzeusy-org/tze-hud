# HUD Publish: full guide

The complete reference behind [SKILL.md](../SKILL.md). Read the section you need.

Publish glanceable content through the five MCP verbs. The runtime owns layout,
styling and contention. Follow [the API](../../../../docs/api.md) for contracts and
[invariants](../../../../docs/invariants.md) for lifecycle evidence. Discover the
running build before using features added after its release; accepted requests
prove admission, not owner visual acceptance.

Use for requests such as "show this on my HUD", "notify me when tests finish",
"ask me on screen", and "update my allocated progress widget". Use
[hud-projection](../../hud-projection/SKILL.md) for session attachment, transcripts
and portal replies; [user-test](../../user-test/SKILL.md) for screenshots, logs,
updates or end-to-end Windows validation.

## Choose a surface

1. Publish directly to the six fixed built-in zones (`notification-area`,
   `alert-banner`, `subtitle`, `status-bar`, `pip`, `ambient-background` —
   especially `zone:notification-area`) without calling `hud_surfaces {}` first;
   if a zone name is wrong, `ZONE_NOT_FOUND` returns the sorted known zone
   names. Call `hud_surfaces {}` before using `widget:<name>`, `dock:<type>`
   (to discover placed widget names, accepted dock types, and param bounds),
   custom zones, checking `held`/`unread`, or recovering from `NOT_ALLOWED` or
   `restarted:true`. `held` marks your holdings, including scheduled content;
   expiry may include presentation delay. `one` marks a single occupant, `max`
   a stack depth, and `busy` a foreign occupant on a single zone. `string<=N`
   is an explicit UTF-8 byte limit.
2. Use a brief notification for a milestone or actionable question. In a scoped
   MCP session (the stdio adapter or HTTP with `Mcp-Session-Id`), keys and input
   queues are isolated per session, so use a short work `key` (such as `"tests"`
   or `"soak"`) and replace it on meaningful changes; unscoped callers (CLI
   fallback, raw HTTP without `Mcp-Session-Id`, gRPC) share one agent namespace
   and must keep caller/session-unique prefixes.
   A card carries one question and at most a couple of short lines. Put depth in
   chat or a PR and name that destination. A notification action may use an HTTPS
   `url` instead of `callback_id` to link to a PR or artifact; never supply both.
3. Follow [repository instructions](../../../../AGENTS.md) and owner presentation
   constraints. Current owner dogfooding rejects the status bar's large slab
   and default portal presentation; prefer
   finite milestone notifications until those surfaces are accepted. Use your
   session's `dock:<type>` widget (e.g., `dock:progress-bar`, `dock:countdown`)
   for standing progress or countdowns — each MCP session gets its own row,
   survives notification stack trims, and clears on exit or after the dock idle
   cap. A card's `progress` belongs to a message the human should notice now
   and leaves with that card. Use an owner-placed `widget:` only when allocated
   to this work and its discovered params fit; never commandeer a shared one.
4. Set a finite, appropriate `ttl_ms`; let owned content expire or clear only
   your keyed notification. Avoid heartbeat updates and repeated empty polling.

If the tools are absent, read [connection setup](connection.md) for
pairing, the MCP adapter, and the CLI's explicit host requirement. If the HUD is
unreachable or rejects the call, continue in chat and report the limitation once.

## Publish and maintain

`hud_publish` takes `surface` plus zone `content` or widget `params`:

<!-- tool: hud_publish -->
```json
{"surface":"zone:notification-area","content":{"title":"Tests","body":"All checks passed","urgency":0},"key":"tests","ttl_ms":10000}
```

| Surface accepts | Payload |
|---|---|
| `text` | `"Build passed"` as `content` |
| `notification` | `{"title":"Tests","body":"Passed","urgency":0}` as `content` |
| Short typed answer | `{"body":"Which database?","actions":[{"label":"Other…","reply":"db:other"}]}` as `content` |
| `status_bar` | `{"entries":{"session-a":"testing"}}` as `content`, with a work `key` |
| `solid_color` | `{"r":0.05,"g":0.1,"b":0.2,"a":1.0}` as `content` |
| `block_card` | `{"title":"Build","blocks":[{"t":"kv","rows":[{"k":"env","v":"prod","tone":"ok"}]}]}` as `content` (also allowed as `blocks` on `zone:notification-area`; see [block cards](block-cards.md)) |
| Widget `params` declaration | `{"progress":0.5,"label":"Tests"}` as `params`, using discovered names/types |
| Countdown `deadline<=24h` | `{"ends_in_ms":300000,"label":"Tests","severity":"info"}`; relative integer ms, starts at presentation |

- Structured zone `type` is inferred from the zone; set it explicitly when
  selecting another accepted type in a mixed zone. Unknown fields are rejected.
  Notifications need a nonempty title or body; `text` is an alias for `body`.
  Urgency is an integer 0–3 (default 1). TTL belongs at the publish top level.
- A nonempty notification `key` replaces that publisher's card in the same zone
  and slot, including fresh content/expiry. Missing or empty keys append. Keys
  are exact, case-sensitive UTF-8, at most 256 bytes. This replacement contract
  is specific to notifications; other surfaces retain their own merge policies.
- For a long job, publish `dock:progress-bar` for this session's standing
  progress bar (one per type per session, no `key`, no `delay_ms`, capped by
  `[dock] auto_clear_ms`, released on exit). Use `"progress":0.4` inside
  notification content when progress belongs to a message the human should
  notice now (a question or announcement) and republish the same key as it
  advances. Use a number from 0 through 1.
- For a short command or ID, add a local button such as
  `{"label":"Copy command","copy":"cargo test -p example"}`. Copy text is
  limited to 2048 UTF-8 bytes without NUL. The card stays and the button
  queues no reply.
- For a short typed answer, use `{"label":"Other…","reply":"session-a:question:other"}`.
  One reply action fits within the four-action limit. Enter sends up to 280
  UTF-8 bytes as `action` and `text`. The card keeps an unsent draft when the
  owner collapses the field.
- Zone TTL defaults to 60000 ms. Action cards instead default to the owner's
  live answer window (currently 60000 ms by default). Explicit `ttl_ms`, including
  `0` for held content, wins; later settings changes do not retime admitted cards.
  Zone-only `delay_ms` is 0–300000; TTL counts from presentation.
- Widgets are durable unless given a TTL; the owner's "Clears after" limit can
  cap even held content. F32 params must be finite and in their declared bounds;
  colors are `#RRGGBB` or numeric `{r,g,b,a?}` channels in 0–1. No geometry or
  transition parameter belongs in an MCP publish. Use only discovered model
  parameters: gauge/progress `severity` selects info/warning/error colors.
  `fill_color` and status `theme` are owner `initial_params`; `tooltip_visible`
  is runtime hover state. Agent attempts reject the whole map.
- Status entries require string values. An empty string removes that entry;
  remove only this session's entry on a shared status surface.

`hud_hold {"surface":"zone:notification-area","ttl_ms":15000}` resets the
holding's expiry without resending. It has no key selector: on a notification
zone it can affect sibling cards held by the same agent. Prefer republishing
one key when extending only that card. Owner widget limits still apply.

`hud_clear {"surface":"zone:notification-area","key":"tests"}`
clears only that publisher's matching active and delayed notifications; a missing
match succeeds. Omitted/empty keys clear **all this agent's content** in that
zone, including pending publishes. A nonempty clear key is only supported for
notification-capable zones. Never use a broad clear on a shared pairing's zone.

## Questions and input ownership

Offer buttons only with safe answer routing and an active consumer. Notifications
accept at most **four** actions, including one reply action. In a scoped MCP
session, prefer label-only actions (`{"label":"Run"}`) whose resolved callback
ID is the label itself whenever **`ttl_ms <= wait_ms`** (the card leaves when
the wait ends) or the card carries a **question-distinct `key`** (echoed on the
returned `hud_input` item). Never use label-only `"dismiss"`, and ensure every
resolved callback ID on one card is distinct (neither duplicate label-only
labels nor a label colliding with another action's explicit `callback_id`).
When a card can outlive its wait without a distinct `key` — and for all unscoped
HTTP/CLI or gRPC callers (gRPC rejects label-only actions) — supply explicit
unique `callback_id`s identifying the session, question, and generation.

<!-- tool: hud_publish -->
```json
{"surface":"zone:notification-area","content":{"title":"Release tests","body":"Run the soak now?","actions":[{"label":"Run"},{"label":"Later"},{"label":"Always run"}]},"key":"soak","ttl_ms":30000,"wait_ms":30000}
```

**Recurring question:** if you will ask the same reversible question again this
task, add a last action `Always <choice>` (within the four-action limit). That
press answers this instance with `<choice>` and applies to later instances of
the same action on the same kind of target until the task ends (request done,
owner changes instruction, or session ends); another session never inherits it.
Say once in chat that you will keep applying it without asking, and persist
nothing to the repo, `AGENTS.md`/`CLAUDE.md`, auto-memory, `bd remember`,
settings, or hooks (propose standing guidance in chat or the PR instead). The
owner revokes it in chat; losing it on compaction or restart is safe (ask again).
Never offer it for deletes, resets/overwrites, migrations, pushes, PR/issue
writes, outward messages, publishes, deploys, merges, secrets/permissions/config,
billed/quota spend, or anything repository or owner instructions say to confirm
each time. A "skip"/"no" choice is always safe to make standing.

`hud_input {"wait_ms":30000,"max_items":20}` returns `items` and `remaining`.
Items have `id`, `s`, and `action` (or portal `text`); keyed notification events
also carry `key`. Typed replies carry both `action` and `text`. A human × has
`action:"dismiss", kind:"dismiss"`; a callback
named `dismiss` has no `kind`. Timeout, silence, expiry and dismiss are not consent.

On a running build that discovers `hud_publish.wait_ms`, prefer a one-call
question: publish callback actions with `wait_ms:30000` (CLI: add
`--wait-ms 30000` to the question publish). A returned `action`
is already consumed and needs no ACK; human × includes `kind:"dismiss"`.
`gone:expired|replaced|displaced|cleared` ends an unanswered card and is not
consent. An ordinary reply without action/gone means the wait ended: continue
with the same safely routed `hud_input` consumer. Cancellation leaves accepted
input queued. Earlier builds retain the three-call path below; discover
before using the new argument.

Route by surface **and** the current callback identity, handle once, then send
`hud_input {"ack":["<handled-id>"]}`. Unacked input repeats with stable ids;
ACKs are idempotent. Input covers every surface this MCP session holds:
another session on the pairing never receives or ACKs your answers, and a
keyless clear removes only your cards. Through the stdio adapter your cards
carry a caption with your folder name; `display_name` on a zone publish
renames it. `wait_ms` defaults to 0 and caps at
55000; a CLI/network timeout does not establish a user's answer.

Unanswered questions appear before other cards in a regular notification stack;
newest-first order is retained within each group. Answered cards lose that priority.
A full notification stack keeps unanswered questions and trims the oldest
other card. When your trimmed card was never answered, `hud_input` returns one
`kind:"displaced"` item (with `key` if keyed) to you alone; republish only if it
still matters, and key cards whose displacement you care about. An armed
`wait_ms` gets `gone:"displaced"` instead.

A publish reply may carry `clipped` (`title`, `body`, `actions`, or widget
parameter names): the HUD would cut that text. Shorten it and republish the
same key, or move the detail behind a link action. No `clipped` means it fits.

Clicking an action disables its card and starts its exit locally. Replacement,
clear and TTL never retract accepted input: validate the callback generation
even if its old card has disappeared. Safe mode returns `SAFE_MODE_ACTIVE` for
mutations; polling remains available. Do not replay uncertain publishes blindly.

## CLI fallback

Use [scripts/publish.py](../scripts/publish.py) when native tools are unavailable;
it reads the paired key internally and supports zones, widgets, hold, selective
clear and explicit input ACKs. Requires Python 3.10+ and a reachable paired HUD.
Because the CLI sends raw HTTP without `Mcp-Session-Id`, all CLI callers share
the unscoped agent namespace: always use caller/session-unique prefixes on
`--key` and `callback_id`, and never issue a keyless `--clear` on a shared zone.
Run from the repo root with `HUD_HOST` set (or pass `--host`). `uv run` also
works. See `--help` for flags and batch format.

```bash
export HUD_HOST=hud-host.example
S=.claude/skills/th-hud-publish/scripts/publish.py
python3 "$S" --list-surfaces
python3 "$S" --zone notification-area --content '{"title":"Tests","body":"Passed","urgency":0}' --key session-a:tests --ttl-ms 10000
python3 "$S" --zone notification-area --clear --key session-a:tests
```

Tool failures carry `isError:true` and `{code,hint}`. Follow the hint; rediscover
for missing zones/widgets, fix fields for `INVALID_ARGUMENT` or
`WIDGET_PARAMETER_INVALID`, and respect `NOT_ALLOWED`. The CLI exits nonzero
on discovery or mutation failure. See the API for the complete error set.
