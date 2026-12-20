# API

For a contract change, update the relevant reference, [invariants](invariants.md)
and token-footprint baseline in the same PR.

- [Publishing and replies](api/publish.md)
- [Identity, permissions and admin routes](api/identity.md)
- [Configuration, widget dock and bindings](api/configuration.md)
- [Keyboard shortcuts, control panel and notification capture](api/controls.md)
- [Design tokens, themes and fonts](api/themes.md)
- [Token budgets](#token-budgets)

## Shape

Each lifecycle stage uses one verb, and both planes use the same verbs.
Each verb works on a **surface**: a string the runtime hands out at
discovery.

| Surface | Form | Plane |
|---|---|---|
| Zone | `zone:<name>`, e.g. `zone:subtitle` | MCP, gRPC |
| Widget instance | `widget:<name>`, e.g. `widget:gauge` | MCP, gRPC |
| Dock widget (one per type per session) | `dock:<type>`, e.g. `dock:progress-bar` ([Widget dock](api/configuration.md#widget-dock)) | MCP |
| Spatial callout | `callout:overlay` | MCP |
| Portal projection | `portal:<projection_id>` | MCP |

| Stage | MCP tool | gRPC message | Notes |
|---|---|---|---|
| Discover | `hud_surfaces` | `SessionEstablished` + current `DegradationNotice` | MCP lists usable surfaces and holdings; gRPC establishes the session |
| Claim + fill | `hud_publish` | `Publish` (zones, widgets) | Claiming is implicit in the first publish |
| Update | `hud_publish` | `Publish` | Latest wins |
| Interact | `hud_input` | none | MCP pulls input and acks it in the same call |
| Hold | `hud_hold` | `Hold` | Renews without resending content |
| Release | `hud_clear` | `Clear` | |
| Reclaim | none (runtime) | none (runtime) | Runs on expiry, disconnect, or human override; a disconnect has no live session to push to |

MCP `tools/list` has five tools. gRPC supports resident zone/widget sessions.

**Viewer close.** Choosing × hides the whole drawer, including its minimized
row. Live attachments keep their drafts and retained history. A fresh output
append reopens its tab without taking keyboard focus. A status change, hold,
ACK or replacement of an existing key leaves it closed. Each append counts
as new output, including unkeyed chunks of a stream. Normal reclamation and
`hud_clear` still end the attachment.

## MCP tools

Standard MCP over JSON-RPC 2.0 (HTTP POST): `initialize`,
`notifications/initialized` (no response), `tools/list`, and `tools/call`.
`ping` answers `{}`. The paired stdio adapter also sends the internal
`notifications/tze/session_state` on its live scope for `/admin/status` and roster marks.
The [opt-in Claude hook](../.claude/skills/hud-projection/references/claude-code-hooks.md)
includes `progress: [completed, total]` in this private snapshot while a plan exists.
Both are unsigned 16-bit integers with `completed ≤ total` and a positive total.
Omission clears counts. A malformed pair invalidates the snapshot. No tool
schema, model response or task text participates in progress delivery.
The runtime ignores other `notifications/*`; the paired stdio adapter consumes
`notifications/initialized` locally and does not forward it, so the runtime
must not require it. A result is one text content block of compact
JSON. Agents never send geometry, styling, or z-order. Times are
milliseconds, named `*_ms`, everywhere.

**Adapter recovery and orderly replacement.** If a Linux/WSL stdio adapter dies
without closing its session, one replacement from the same live client (matching
process, cwd, client identity, pairing and endpoint, after confirming the prior
adapter is gone) may rejoin the live primary session on the HUD; matching label
alone grants nothing. On rejoin, portals, keyed questions, widgets and queued
input keep their lifetimes and ownership without republication, while prior
sibling hook approvals are discarded; otherwise a fresh session opens. A local
watcher releases an abandoned session after 30 s of confirmed adapter death
unless rejoined (see [Sessions](api/identity.md) for the wire protocol; silence
and network loss never start the timer; clean shutdown releases at once).

During restart or signed self-update, compatible builds transfer live primary
sessions directly (same pairing, grants, session ID, portal history, fitting
drawer placement, unanswered keyed questions, eligible widgets and un-ACKed
input); rediscover with `hud_surfaces` and check holdings/input before retrying
interrupted calls. Unscoped calls, hook approvals, drafts, active waits,
transient presence, scheduled publishes and paused agents do not transfer, and
no transcript is saved for a cold start or crash. When the stdio adapter opens
a replacement scope after HTTP 404, the first successful tool result includes
`restarted:true` once; rediscover before republishing.

**`hud_surfaces`** has no params. It returns one compact entry per surface:

```json
{"surfaces":[
  {"s":"zone:subtitle","accepts":"text","one":true},
  {"s":"zone:notification-area","accepts":"notification","max":5,"held":true,"expires_in_ms":4200},
  {"s":"widget:gauge","params":{"level":"number 0..1","label":"string<=12"}},
  {"s":"dock:progress-bar","params":{"progress":"number 0..1","label":"string<=32","severity":"enum info|warning|error"},"held":true,"expires_in_ms":840000},
  {"s":"portal:claude-main","state":"attached","pending_input":1,"unread":3}
]}
```

It omits UUIDs, geometry and timestamps. Holdings carry `held: true` (including
scheduled zone publishes, whose `expires_in_ms` includes presentation delay).
Single-occupant zones carry `one:true`; stacks carry `max:N`. Full notification
stacks trim the oldest non-question first (an unanswered question is a live
card with a callback action and no accepted answer); an all-question stack
drops its oldest question, or an arriving non-question, on both MCP and gRPC.
Regular stacks present unanswered questions first, newest-first per group
(answered, expired, link-only and copy-only cards have no question priority);
alert banners keep severity order. Portal entries include per-portal
`pending_input:N` and `unread:N` (omitted at 0; check `unread` before
re-notifying). `busy:true` appears only when another agent holds a
single-occupant zone. MCP accepts lists omit `static_image` (gRPC-only); `zone:pip`
advertises `solid_color|block_card` (images inside `block_card` or notification `blocks`
reference rasters uploaded via same-pairing gRPC `ResourceUpload*`). String
limits show as `string<=N` (else `string`); numeric hints show `number lo..hi`
(finite f32) or `integer lo..hi` for `f32_integer = true` (`2` and `2.0` match;
fractions fail with `<widget>.<param> must be an integer in lo..hi` on both
planes). Only `audience = "model"` params appear; `owner`/`runtime` params fail
atomically on both transports. `dock:` entries follow
[Widget dock](api/configuration.md#widget-dock).

**Portal project.** Native conversations have a project and separate topic.
Adapters pass `params._meta["tze-hud/project"]` on `initialize` (nonblank UTF-8
≤128 bytes, no control chars; outside tool args). Topic defaults to portal id
and changes via `display_name`; see [session metadata](api/identity.md). Project
never selects an input queue.

In `tools/list`, only `hud_surfaces` has `readOnlyHint:true`; only `hud_hold`
and `hud_clear` have `idempotentHint:true`.

**`hud_publish`** claims or updates a surface. See the
[publishing reference](api/publish.md) for payloads, limits and replies.
For `callout:overlay` (granted by `callout` or `*` in `agents.toml`), `content`
is `{target: "foreground" | "display:primary" | "display:<key>", shape: "box" | "ring" | "spot" | "arrow", rect | point | from/to, radius?: "s"|"m"|"l", label?, tone?: "accent"|"info"|"caution"|"danger"}`
in normalized `0..1` target coordinates with mandatory finite `ttl_ms` in
`1..=30000` (default `8000`). `"foreground"` captures the active external HWND
at admission (including when `delay_ms > 0`), follows its visible bounds via an
on-demand WinEvent hook while active, and hides while occluded or minimized
without pausing TTL. Callouts are click-through, non-focusable, capped at 6 per
session and 12 global, and support keyed replacement, finite `hud_hold`, and
keyed or full `hud_clear`.

**Declarative block cards** are supported on `zone:notification-area` (additive
`blocks` array on notification content, alongside existing `<= 4` `actions`,
`reply`, `progress`, `wait_ms`, and `key`) and `zone:pip` (`type: "block_card"`
or inferred from `{"title"?, "blocks": [...]}`). Cards allow `<= 8` blocks,
`<= 4,096` deterministic measured bytes, `<= 1` `image` block, and `<= 16`
image-local `0..1` vector annotations (`box`, `ring`, `spot`, `arrow`) across
five orthogonal block kinds (`text`, `kv`, `sparkline`, `bar`, `image`) using a
closed six-value token-only `tone` (`neutral | muted | primary | ok | warn | error`).
Schema/coordinate/unknown-key/unauthorized-raster errors return `INVALID_ARGUMENT`;
cap overflows (`> 8` blocks, `> 4,096` bytes, `> 1` image) and notification
`blocks` sent to `zone:alert-banner` return `CONTENT_REJECTED`. Truncated block
text or overflowed trailing blocks report exact `clipped` keys
(`"blocks[i].text"`, `"blocks[i].v"`, `"blocks[i].caption"`, `"blocks"`).

For example, publish a notification whose button arrives at `hud_input` as
`{"action":"approve","s":"zone:notification-area",...}`:

```json
{"surface":"zone:notification-area","content":{"body":"Build complete","urgency":1,"actions":[{"label":"Approve","callback_id":"approve"}]},"ttl_ms":10000}
```

**`hud_hold`** `{surface*, ttl_ms*}` extends a holding, for any surface type.
On a zone or widget, `ttl_ms` replaces the expiry with now + `ttl_ms` (not
the original deadline), and 0 holds until `hud_clear`. A delayed publish
that has not presented yet counts as held: its new expiry counts from
presentation. A visible
notification's fade moves with it; a held one never fades.
Positive zone/widget Hold TTLs use saturating millisecond conversion and absolute
expiry arithmetic across the admitted `u64` range; they cannot wrap to a short
lifetime. The widget owner's auto-clear limit still applies; a dock widget
holds within the dock's limit ([Widget dock](api/configuration.md#widget-dock)).
While agents are paused, fresh MCP and gRPC Hold requests return
`SAFE_MODE_ACTIVE` before changing active or delayed content, expiry or leases.
A request waiting for the scene lock rechecks pause when it acquires it;
resuming restores ordinary Hold behavior. Replaying an already completed gRPC
sequence still returns its cached result without applying another Hold.
On a portal, `ttl_ms` keeps it (and its transcript) attached for that long,
or until `hud_clear` when 0, even with no other calls. Without a hold, a
portal is degraded after 30 s with no publish, poll, or hold, and reclaimed
30 s later.

**`hud_clear`** `{surface*, key?}` releases a zone publication, a widget
instance, the caller session's dock widget, or a portal (detach). With a nonempty key, it clears only that
publisher's matching notification in a notification-capable zone, including
matching delayed notification publishes. Sibling keys, foreign publishers and
nonnotification content in mixed zones or other scheduled publications survive.
A missing match succeeds. Cancelled publications leave no wake deadline.
Missing or empty keys clear all of the caller's content on the surface,
including delayed publications.
The same exact 256-byte key bound applies before mutation. Nonempty keys on
widget, portal or nonnotification-zone clears return `INVALID_ARGUMENT`.
The gRPC `Hold` and `Clear` behave the same on zones. An internal scene
`ClearZone` mutation clears only active publications and never cancels pending ones.

**`hud_input`** `{ack?: [input_id], wait_ms?, max_items?}`

- Returns input from every held surface, oldest first:
  `{"items":[{"id":"i7","s":"portal:claude-main","text":"yes, ship it"}],"remaining":0}`.
- Notification callbacks use `{"id":…,"s":"zone:notification-area","action":"approve"}`;
  validated human × uses `{"id":…,"s":"zone:notification-area","action":"dismiss","kind":"dismiss"}`
  (a callback named `dismiss` has no `kind`; callback activation disables the
  card and emits no human-X). Keyed items snapshot `"key":"…"` before removal;
  later replace/clear/expiry never alter already-accepted items or ACK ids.
  TTL expiry, `hud_clear` and stale releases never emit human-X.
- Sent replies use `{"id":…,"s":"zone:notification-area","action":"describe","text":"use staging"}`
  (plus `"key"` when keyed). Only committed replies enter input; an armed
  `hud_publish wait_ms` can consume the exact answer and return `action`/`text`.
- An unanswered, unexpired card trimmed from a full stack queues one
  `{"id":…,"s":"zone:notification-area","kind":"displaced"}` item (with `"key"`
  if keyed) for its publisher only (none on expiry, clear, same-key replace,
  answered cards, or an armed wait returning `gone:"displaced"`). Per-publisher
  receipts replace same-key older ones and cap at 5 (oldest drops first; human
  events are never evicted for them).
- Accepted notification events sit in an in-memory growable per-publisher FIFO
  with stable ids until `ack`; publishers cannot evict or ACK each other. Portal
  replies keep their existing bounds, TTL, clear and reclaim rules. Keys name
  reusable visual slots, not answer nonces; an old human × or delayed keyed
  clear may cancel a replacement card (the stdio adapter routes by callback
  nonce; cancelled questions fall through to the terminal and cancelled nudges
  stay silent).
- `ack` confirms earlier items once per call (idempotent); unacked items
  redeliver. `max_items` bounds the result (`0` reads `remaining` without
  consuming). Notification items precede portal replies chronologically.
- The paired stdio adapter may deliver a main Claude Code session's owner
  answers (portal replies, typed card replies, presses and human dismisses; not
  displaced receipts) to its PostToolBatch hook and ACK them as that session.
- Opt-in [hooks](../.claude/skills/hud-projection/references/claude-code-hooks.md):
  the **roster reply hook** reads one instruction via `params._meta["tze-hud/turn"]`
  (echoing `reply_turn`) as `{"id":…,"s":"dock:session","text":"use staging"}`
  (with `tze-hud/dock-only: true` before first publish; ordinary polls never see
  it); **AskUserQuestion** publishes through the adapter's sibling scope with
  answer window + 5 s grace; **idle nudge** publishes a 10 min sibling card
  cleared on new main activity and wakes only its Claude session.
- `wait_ms` defaults to 0 and caps at 55000 (event-driven wake on committed
  input, single absolute deadline + final check, no 150 ms polling). An active
  finite poll protects only its agent from portal idle degradation (including
  first attach) until completion/cancellation; reclaim, holds and TTLs still
  apply. Hub/scene acquisition waits up to the request deadline or 500 ms
  cooperatively, else returns `INTERNAL` (`input state busy; retry hud_input`).
  `poc_demo` retries only that error with a 100 ms bound and 10 ms backoff,
  printing every attempt's token cost; canonical calibration never retries.
- Accepted local portal replies echo in the submitting maintenance turn inside
  the 100 ms output pacing slot; refused replies add no input and show urgent
  local feedback. Scene readiness is separate from physical presentation.

### Errors

Every tool failure is a tool result with `isError: true` whose text is
`{"code":"ZONE_NOT_FOUND","hint":"no zone subtitles; known: notification-area, subtitle"}`.
Only an unusable request (bad JSON, unknown method or tool, missing or
unknown PSK) is a JSON-RPC error.

- The message isn't repeated. The hint names the next call.
- A portal argument refusal names the field and its limit: `portal id is
  1..128 bytes`, `display_name is 1..128 bytes`, `portal key is 1..128
  bytes; omit key to append`, `wait_ms on a portal needs expects_reply:true`
  (`INVALID_ARGUMENT`), and `portal publish is at
  most 16384 bytes; split it` (`CONTENT_REJECTED`). A scene refusal whose own
  text is internal, and can carry ids, returns one fixed hint per code
  instead, such as `request not accepted; call hud_surfaces and resend`.
- Typed zone content is strict: an unknown or nested key is `INVALID_ARGUMENT` with the allowed keys in the hint, and so is empty content (a notification with no title or body, `stream_text` without text, `solid_color` missing r/g/b; over gRPC, a blank notification).
- Invalid widget values return `WIDGET_PARAMETER_INVALID` with the parameter
  and its required type/range; invalid urgency/status entries/inner TTL return
  `INVALID_ARGUMENT`. Mixed valid/invalid updates reject whole before changing
  publications, current parameters, transitions or MCP lease renewals.
- Dock refusals change nothing. A `key` field on a dock publish or clear is
  `INVALID_ARGUMENT` `one dock widget per type per session; no key`; another
  field that does not apply reads `<field> doesn't apply to dock widgets`, and
  a positive `delay_ms` reads `dock widgets publish immediately; omit
  delay_ms`. A type not in `accepts` is `WIDGET_NOT_FOUND` with
  `dock accepts: <types>`. A new row with none free is `CONTENT_REJECTED`
  `dock full; show this in a card`. A dock hint that would pass 60 bytes is
  replaced by a fixed one that points at `hud_surfaces`.
- A sequence-valid post-handshake gRPC `ClientMessage` with no recognized request payload returns `RequestResult{ok: false, code: INVALID_ARGUMENT}` with a hint to use the current schema and a supported request. This covers empty envelopes and requests containing only unknown or removed fields. Protobuf discards those fields, so the server cannot identify the discarded request tag or name. Unknown fields alongside a recognized request keep its normal behavior.
- Codes are a closed set shared by both planes (invariant 8;
  `crates/tze_hud_scene/src/error_codes.rs` `ERROR_CODES`, kept in sync with
  this list by a test). gRPC `RequestResult.code` uses the same set, checked
  by `grpc_codes_are_in_the_shared_set`.

| Code | Meaning |
|---|---|
| `INVALID_ARGUMENT` | Unknown field, wrong type, or bad surface string |
| `NOT_ALLOWED` | The agent's `allow` list doesn't cover the surface, or another of its sessions owns the portal id |
| `NOT_HELD` | `hud_hold` with nothing to extend or a portal the agent never attached |
| `ZONE_NOT_FOUND` | No such zone |
| `WIDGET_NOT_FOUND` | No such widget instance, or a type the dock does not accept |
| `WIDGET_PARAMETER_INVALID` | Unknown widget param, or a value of the wrong type or range |
| `CONTENT_REJECTED` | The zone doesn't accept this content, or is full; the dock is full; a portal publish or input too large |
| `LEASE_NOT_ACTIVE` | The agent's lease lapsed mid-call; retry |
| `SAFE_MODE_ACTIVE` | The human paused agents |
| `TIMESTAMP_TOO_FUTURE` | `delay_ms` beyond the scheduling horizon |
| `TIMESTAMP_TOO_OLD` | gRPC timing hint further in the past than the staleness window |
| `TIMESTAMP_EXPIRY_BEFORE_PRESENT` | gRPC `expires_at_us` is not after `present_at_us` |
| `BUDGET_EXCEEDED` | A portal rate limit or full input queue; the hint names the next call |
| `UNAVAILABLE` | The portal service isn't running or the HUD is unavailable |
| `INTERNAL` | Runtime fault |

## gRPC (resident sessions)

There is one bidirectional `Session` stream
(`crates/tze_hud_protocol/proto/session.proto`), and its message set is cut
down to the lifecycle. The widget dock is MCP-only, so resident gRPC clients
have no production progress bar (or countdown); gRPC publishes only to
owner-placed `widget:` instances declared in config (such as `main-gauge` and
`main-status` in `production.toml`, or `main-progress` in `benchmark.toml`).

| Client → server | Server → client |
|---|---|
| `SessionInit{agent_id, auth_credential}` | `SessionEstablished{session_id, namespace, heartbeat_interval_ms, …}`, then current `DegradationNotice` |
| `Publish{surface, content \| params, ttl_ms, present_at_us?, expires_at_us?, key?}` | `RequestResult{seq, ok, code?, hint?, ttl_ms?}` |
| `Clear{surface, key?}` (zone or widget) | `RequestResult` |
| `Hold{surface, ttl_ms}` (zone or widget) | `SessionSuspended` / `SessionResumed` (safe mode) |
| `ResourceUpload*` (images), `Heartbeat`, `SessionClose` | Resource upload replies, `Heartbeat`, `DegradationNotice` |

`Publish.key` remains wire field 7. `Clear.key` is additive string field 2;
its empty protobuf default preserves old clients. Keyed notification replacement,
pending-publish cancellation on immediate or delayed keyed `Publish`,
selective clear, byte validation and authenticated publisher isolation match MCP.
`NotificationActionProto` keeps label (1), callback_id (2), url (3) and
optional copy (4). Optional `string reply = 5` carries the typed-answer callback
id. Notification answers from resident streams use the agent's existing
unscoped `hud_input` namespace. The same paired agent reads and acknowledges
them through MCP without an `Mcp-Session-Id`. A scoped MCP session on that
pairing owns only its own answers. Another agent owns a different namespace.

Public `ClaimTile`, `MutationBatch`, `SceneSnapshot`, `Reclaimed`, placement
and tile surfaces are removed. Their wire tags and names stay reserved.
Only structured PSK credentials authenticate `SessionInit`. Legacy PSKs,
local-socket credentials and protocol-version negotiation are removed.
The handshake sends no scene content, foreign portal transcript or draft.

A transport termination, explicit close, or termination by the existing
receive-timeout handling ends the resident session. The runtime clears that
session's active and scheduled publications, aborts its pending uploads and
returns its admission slot. A client reconnects with `SessionInit` to establish
a fresh origin and republish its desired state. `SessionResumed` means leaving
safe mode on a connected stream. The removed reconnect envelope and response
and their token fields have reserved tags and names. A removed resume envelope
as the first message receives `SessionError(INVALID_HANDSHAKE)`; a
sequence-valid removed-only envelope on an active stream follows the existing
`INVALID_ARGUMENT` request path. An old token field on a valid `SessionInit`
is ignored by protobuf.

A successful RGBA8, PNG or JPEG upload grants the current authenticated pairing
use of that image through `StaticImageRef` in a zone allowing static images, and
through `image` blocks in declarative block cards on `zone:notification-area` and
`zone:pip` (on both gRPC and same-pairing MCP `hud_publish` via read-only
pairing-verified `RasterLookup`).
A first grant requires the matching bytes, type and dimensions even when another
namespace stored the same hash. PNG/JPEG dimensions may be omitted as zero;
nonzero dimensions must match the decoded image. Digest-only reuse requires a
current matching grant. Unknown, foreign or unusable image references return
`INVALID_ARGUMENT` with the same resource hint on a non-ephemeral zone; an
ephemeral zone keeps its fire-and-forget behavior. Rejected references add no
active or scheduled content. Admission and due application both check the
current pairing. Unpair or re-pair invalidates that pairing's grants; ordinary
allow-list edits retain connected permissions and grants. A revoked stream
cannot Clear, Hold or replace its fresh pairing's content. SVG and font uploads
keep their existing behavior and do not grant resident static-image use.

Resident input events, subscription confirmations, element reposition notices and
frame-presented telemetry are removed. Their envelope and handshake tags and names
stay reserved. Keyboard, pointer, focus, portal input/ACK and scroll remain local
runtime behavior. The runtime retains its internal input-to-present measurements;
it sends no resident frame receipt.

Composer editing is local to native portals. Only accepted submissions enter the
portal input queue returned by `hud_input`; resident sessions receive no draft
snapshots, submit or cancel events. The retired resident event messages cannot
activate the internal native composer flag.

- **Every `RequestResult` carries `code` + `hint`.** Scene validation hints
  reach the agent rather than being flattened to `MUTATION_REJECTED`.
  `seq` echoes the request's `sequence`, including legacy zero and rejected
  empty/unknown-only envelopes; those rejections keep the stream open.
  Ephemeral zone publishes get no reply. `Hold` and `Clear`
  retransmits replay the cached reply.
- **Timing hints are honored**, not just validated: `present_at_us` holds
  content, and `expires_at_us` sweeps it (invariant 1). On `Publish`,
  `expires_at_us` wins over `ttl_ms`, which counts from presentation.
- **Zero means the surface default on `Publish`.** Omitted scalar fields
  arrive as zero. With both `ttl_ms` and `expires_at_us` zero, notifications
  with actions use the owner's live `[runtime] answer_window_ms` (default
  60000), counted from `max(now, present_at_us)` and stored at acceptance.
  Positive `ttl_ms` wins over this default, and `expires_at_us` wins over
  both. Changing the setting affects later accepted publications only; it
  never retimes active or already-scheduled cards. Notifications without
  actions keep 8 s (urgency 0/1), 15 s (2), or 30 s (3+) from presentation.
  Other zone content and widget publications have no derived content expiry.
  MCP's ordinary omitted zone TTL remains 60 s, and its explicit `ttl_ms: 0`
  holds even an action notification until cleared.
- **Hold0 means until cleared for both zones and widgets.** Publish first,
  then `Hold{surface, ttl_ms: 0}`.
  Hold removes content expiry from the agent's active and pending publications
  on that zone; it is namespace-wide, not limited to one merge key. Pending
  content still waits for `present_at_us`, and `Clear` cancels it. The two
  requests are not atomic: if nothing remains when Hold arrives, it returns
  `NOT_HELD`. A later Publish uses its own timing, so republishing a
  notification can restore an expiry. Held content remains subject to
  clearing, human override and lease/session-origin reclamation (invariant 4);
  Hold does not make a lease immortal. There is no atomic held mode on Publish.
- **No wire mutations.** The protocol defines no node, mutation or batch
  message; scene mutations exist only in-process. Native portal rendering uses
  checked direct scene methods.

## Token budgets

`token_footprint` (CI) records o200k tokens per flow two ways: **wire** (the
full JSON-RPC request and response bodies) and **model-visible** (the tool
name and arguments plus the result text: what enters the model's context).
The budgets are enforced on model-visible tokens; the JSON-RPC envelope adds
about 50 tokens per call that the model never sees. Both measures are
baselined against regressions.

The same artifact separately reports `client_layer.skill_bodies` (the complete
`th-hud-publish` and `hud-projection` `SKILL.md` files, including frontmatter,
counted with that pinned tokenizer) and `client_layer.model_turns` (one per
executed `tools/call`; protocol `tools/list` is zero). Each skill file has a
ceiling of 1,000 tokens (owner decision, 2026-11-09). A skill leads with a
one-call formula table, then routing and safety rules; the detail is in its
`references/`. A checked fixture
([`skill_routing_intents.json`](../scripts/ci/skill_routing_intents.json))
lists the intents each body must still route. These measures do not alter
canonical MCP flow bytes, fingerprints or budgets. Skill and reference JSON examples are
checked against production MCP argument types by
[`skill_json_examples_use_production_arguments`](../crates/tze_hud_mcp/tests/skill_examples.rs);
the [annotation convention](../.claude/skills/th-hud-publish/references/examples.md)
distinguishes arguments from responses and partial configuration examples.

| Measure | Before T5 (wire) | Wire | Model-visible | Budget (model-visible) |
|---|---|---|---|---|
| `tools/list` | 4,418 | 730 | 693 | ≤ 900 |
| Discover (default scene) | ~430 (`list_zones`) | 215 | 145 | ≤ 150 |
| Zone publish | ~197 | 90 | 39 | ≤ 80 |
| Four-option notification ask + returned answer + ACK | — | 273 | 114 | ≤ 120 |
| Four-option notification ask-and-wait (`notification_choice_wait`) | — | 129 | 77 | ≤ 90 |
| Four label-only options ask-and-wait (`notification_choice_labels`) | — | 117 | 65 | ≤ 85 |
| Widget publish | ~168 | 73 | 22 | ≤ 80 |
| Portal: attach+publish+hold, poll, ack, clear | ~575 over 5 round trips | 343 over 4 | 137 over 4 | ≤ 250 |
| Portal ask-and-wait (`portal_ask_wait`) | — | 124 | 73 | ≤ 90 |
| Discover (unheld `production.toml`: 6 zones, 2 widget instances, 2 dock surfaces, `callout:overlay`) | n/a | 341 | 263 | ≤ 270 |
| Error | up to ~212 | 101 | 45 | ≤ 60 |

All rows use canonical flow version 4 and `tiktoken-rs` 0.12.0 (`o200k_base`);
the gate requires two byte-identical final-source measurements, and PRs record
owner decisions on flow-byte or ceiling changes. `tools/list` measures 2,928
model-visible bytes / 693 tokens (including `callout:overlay`, owner-approved
2026-12-20T16:02:01Z), default `discover` measures 494 model-visible bytes / 145
tokens (≤150), and `portal_ask_wait` measures 260 model-visible bytes / 73
tokens (427 wire bytes / 124 wire tokens, ceiling 90, one call); fresh unheld
`production.toml` discovery (with `[dock] accepts = ["progress-bar", "countdown"]`
and `callout:overlay`) measures 923 model-visible bytes / 263 tokens (1,220 wire
bytes / 341 wire tokens), within the 270-token ceiling.

- `notification_choice` publishes Ship/Hold/Skip/Open, activates Skip via
  `SceneGraph::activate_notification`, polls `hud_input` and ACKs (all 3 calls
  count toward ≤120). `notification_choice_wait` (`wait_ms:30000`, `ttl_ms:0`)
  and `notification_choice_labels` (label-only, `ttl_ms:30000`, frozen clock)
  return the answer in one call without polling/ACK.
- `notification_action_limit_error` holds its `result_text` to ≤60 tokens.
  Default fields (`reattached`, `pending_input`, `remaining`) stay byte-identical
  and outcome receipts (`clipped`, `unread`, displaced) stay omitted on canonical
  flows. The local readiness pipe signals activation outside MCP; ordering does
  not promise success under external contention.
- Portal calibration uses 4 round trips (first poll has no ACK; steady loops
  piggyback ACK on poll). `poc_acceptance` checks `production.toml` end to end
  (≤270 unheld; 285 live-state envelope; required state fields are never dropped to fit).

## Runtime ownership

1. **Public agent-owned tiles are deferred.** The session exposes zones,
   widgets, uploads, input and events. The deferred tile spec and entry
   criterion remain in hud-x1wuq.
2. **Geometry belongs to the runtime.** No public tile placement or mutation
   route is exposed.
3. **Leases have no priority.** Chrome is structurally above agent
   content, and ties go to claim order.
4. **Portal tile mutations are internal.** Accent, composer interaction,
   and portal surface state stay inside the runtime; agents drive the portal
   through `hud_publish`. The one exception is the native unread count, which
   agents read as `unread` on the portal's discovery entry and publish replies
   (owner decision hud-ljhku.5 R5.4 = B, 2026-11-22). Because the count clears
   only when the viewer frame reaches the OUTPUT tail, an agent can infer that
   output was not presented, including while the panel is open or the portal
   is hidden.
