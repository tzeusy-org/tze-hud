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

**Viewer close.** The hover × hides the whole drawer, including its minimized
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

If a Linux/WSL stdio adapter dies without closing its session, a replacement
started by the same live client can rejoin the primary session on the running
HUD. The adapter checks the private record against the client process, working
directory, client identity, pairing and endpoint, and verifies that the prior
adapter is gone. Only one replacement can claim the record. The server must
confirm the same live primary session for that agent. A matching label alone
does not grant access.

With a compatible HUD and Linux/WSL adapter, a local watcher waits for the
adapter process to die. After 30 seconds it makes one attempt to release the
abandoned session, including indefinite holds, pending hook approvals and
unacknowledged input. A successful rejoin before release protects the new
owner from the old watcher's request. Silence and network loss alone never
start the timer. Existing content lifetimes still apply during grace and if
the watcher or HUD is unavailable. Clean shutdown releases immediately.

On recovery the original portal, keyed questions, widgets and queued input
keep their existing lifetimes and ownership. Nothing is republished. Pending
hook approvals belong to the previous adapter's separate session and are
discarded. A missing or unverifiable record, a live previous adapter, or an
unavailable old scope leads to a fresh session.

**Orderly HUD replacement.** Compatible builds transfer live primary MCP
sessions directly during restart and signed self-update. With the same
pairing and grants, keep using the same session ID. Retained portal history,
drawer placement that still fits, unanswered keyed questions, eligible
widgets and queued unacknowledged input keep their original owners and
deadlines. Rediscover with `hud_surfaces` after reconnecting. A restored
session receives no loss notice. An interrupted request can have run, so
check holdings and input before retrying.

Unscoped calls, hook approvals, unsent drafts, active waits, transient
presence and scheduled publishes do not transfer. The handoff skips paused
agents. Content must still fit the new configuration. No transcript is
saved to disk for a cold start or a crash.

When the paired stdio adapter replaces an established session after HTTP 404,
the first successful tool result on the new scope includes `restarted:true`
once. Rediscover holdings before republishing. The old scope may have expired
or been released. No pending question is replayed automatically.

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

It includes nothing the model doesn't act on: no UUIDs, geometry, or
timestamps. Holdings are the entries with `held: true`; `held` is omitted
otherwise. Scheduled zone publications count as held before presentation;
`expires_in_ms`, when present, includes their presentation delay.
Single-occupant zones carry `one:true`; stacks carry `max:N`. A full
notification stack trims its oldest card that is not an unanswered question.
An unanswered question is a live card with a callback action and no accepted
answer. Only a stack of nothing but questions drops its oldest question. An
arriving non-question at such a stack is itself the card trimmed. The rule
is the same on MCP and gRPC admission. Regular
notification stacks present unanswered questions first, newest-first within
the question and other-card groups, so a retained question stays reachable
during a burst. Answered cards, expired cards and cards with only link or copy
actions have no question priority. Alert banners keep their severity ordering.
A portal entry carries `pending_input:N` for that portal's own queued replies
(omitted at zero; unlike portal `hud_publish`, it stays per-portal so multiple
portals in one scope do not double-count) and `unread:N` when the viewer has N
output units it has not yet scrolled to (also omitted at zero). Check `unread`
before re-notifying. `busy:true` appears only
when another agent currently occupies a single-occupant zone.
MCP accepts lists omit `static_image`: resource upload is on gRPC. Strings with
an explicit positive byte limit appear as `string<=N`; others as `string`. Numeric discovery hints use JSON `number` with the
declared bounds (for example `number 0..1`); admission still enforces finite f32.
A whole-number count (`f32_integer = true` in the manifest) appears as
`integer lo..hi` (for example `"step":"integer 0..12"`). `2` and `2.0` are the
same count; a fraction is refused on both planes, never floored, and every
refusal of such a count reads `<widget>.<param> must be an integer in lo..hi`.
Widget discovery includes only parameters with `audience = "model"` (the
manifest default). `owner` and `runtime` parameters remain declared for local
configuration/rendering but are rejected atomically on both agent transports.
`dock:` entries follow [Widget dock](api/configuration.md#widget-dock).

**Portal project.** Each native conversation has a project and a separate topic.
The adapter supplies `params._meta["tze-hud/project"]` on `initialize`, outside
the model's tool arguments. The project is a nonblank UTF-8 name of up to 128
bytes without control characters. The topic defaults to the portal id and
can change via `display_name`. See [session metadata](api/identity.md) for
inheritance and older clients. The project never selects an input queue.

In `tools/list`, only `hud_surfaces` has `readOnlyHint:true`. Only `hud_hold`
and `hud_clear` have `idempotentHint:true`; publish/input make neither claim.

**`hud_publish`** claims or updates a surface. See the
[publishing reference](api/publish.md) for payloads, limits and replies.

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

- Returns input from every surface the agent holds, oldest first:
  `{"items":[{"id":"i7","s":"portal:claude-main","text":"yes, ship it"}],"remaining":0}`.
- Notification callbacks keep their existing shape:
  `{"id":…,"s":"zone:notification-area","action":"approve"}`. A validated
  human notification × uses `{"id":…,"s":"zone:notification-area","action":"dismiss","kind":"dismiss"}`.
  A publisher callback named `dismiss` has no `kind` field. Callback activation
  already disables its notification locally and finishes a finite chosen exit;
  it emits no second human-X event. Keyed callbacks and human-X items also
  include `"key":"…"`, snapshotted from the exact activated card before its
  removal. Unkeyed items omit it. Replacement, clear and expiry never rewrite
  or retract input already accepted into the scene FIFO, retained by MCP or
  encoded in a response; its key and ACK id remain stable.
  TTL expiry, `hud_clear` and stale/unmatched releases do not emit human-X input.
- A sent reply uses `{"id":…,"s":"zone:notification-area","action":"describe","text":"use staging"}`
  and includes the activated card's `key` if present. Only committed answers
  reach input. An armed `hud_publish wait_ms` can consume the exact answer and
  return its `action` and `text` in the publish result.
- A card trimmed from a full notification stack before anyone answered it
  queues one `{"id":…,"s":"zone:notification-area","kind":"displaced"}` item
  (with `"key"` when the card was keyed) for its publisher only. Expiry,
  `hud_clear`, same-key replacement, answered or already-expired cards, and a
  card whose armed `wait_ms` call returns `gone:"displaced"` queue nothing.
  Receipts are bounded for publishers that never poll: a newer receipt for the
  same key replaces the older one, and at most 5 wait per publisher (the oldest
  receipt drops first; accepted human events are never dropped for them).
- Accepted notification events are retained in a growable per-publisher FIFO,
  with stable ids until `ack`; one publisher cannot evict or acknowledge another's
  records. Retention is in memory, with no crash/disk durability claim. Portal
  replies keep their existing admission bounds, TTL, clear and reclaim rules.
  A key identifies a reusable visual slot, not an answer-generation nonce.
  Under owner option D, an old accepted human × or delayed keyed clear may
  cancel a replacement card. The stdio adapter routes answers by callback
  nonce and owns the stale-cancellation race tests (`hud-rf026.3.2`).
  A cancelled question falls through to the terminal and a cancelled nudge
  stays silent. The API keeps the existing key-only routing contract.
- `ack` confirms earlier items once per call; unacked items are redelivered.
  `max_items` limits the result and `remaining` reports the retained backlog;
  zero returns the backlog without consuming it. Notification FIFO items precede
  portal replies in their existing chronological order.
- The paired stdio adapter may hand a main Claude Code session's owner answers
  (portal replies, typed card answers, presses and human dismisses on its cards;
  not displaced receipts) to its PostToolBatch hook and ACK them as that
  session; that session's `hud_input` then never returns them.
- The [opt-in roster reply hook](../.claude/skills/hud-projection/references/claude-code-hooks.md#roster-instructions)
  can also receive one instruction before a session has published anything.
  Its private `hud_input` poll echoes the active `reply_turn` from
  `notifications/tze/session_state` in `params._meta["tze-hud/turn"]`.
  A line arrives as `{"id":…,"s":"dock:session","text":"use staging"}`.
  Before the first publication, `tze-hud/dock-only: true` in that metadata
  leaves other input alone. Ordinary polls cannot read roster instructions.
- The opt-in [AskUserQuestion hook](../.claude/skills/hud-projection/references/claude-code-hooks.md#askuserquestion-choice-cards-opt-in)
  publishes through the paired adapter's sibling scope, where the adapter
  consumes and ACKs the presses. It uses the reported answer window plus the
  five-second press grace as its local wall-clock bound.
- The opt-in [idle nudge hook](../.claude/skills/hud-projection/references/claude-code-hooks.md#one-tap-idle-nudges-opt-in)
  publishes a ten-minute button card through the same sibling scope. The
  adapter matches the idle notice to the completed main prompt and clears the
  nudge on new main activity. A selected button wakes only its Claude session.
- `wait_ms` defaults to 0 and caps at 55000. The caller's armed readiness wait
  wakes on committed input and uses one absolute deadline with a final queue
  check. It neither polls every 150 ms nor changes the stdio adapter's 60 s cap.
  A finite active poll protects only its agent from idle degradation, including
  first attachment; completion/cancellation releases ownership without a future
  heartbeat. Explicit upstream loss, reclaim, holds and input TTL still apply.
- Acquiring the scene or portal Hub waits within the same request deadline,
  or 500 ms from the attempt when that is later, so a poll with no `wait_ms`
  or an ACK outlasts a transient holder (a frame turn) instead of failing.
  A contended Hub waits cooperatively without blocking the async executor;
  ordinary empty input waits remain event-driven. If contention outlasts that
  bound, the call can return `INTERNAL` with `input state busy; retry hud_input`.
  Repeating the same ACK is safe:
  acknowledgements are idempotent and unacknowledged input keeps its stable id.
  The production `poc_demo` client retries only this exact typed input error,
  with one 100 ms recovery deadline and 10 ms cooperative backoff. A retried
  positive `wait_ms` may still wait until the original input deadline, with
  a fixed 100 ms response allowance after it. Default-zero polls and ACK
  arguments stay unchanged and recovery remains bounded by 100 ms. Every
  actual attempt prints its request/error
  or success token cost. Other tool, transport and protocol errors fail normally;
  the canonical token calibration does not retry or omit an attempt.
- An accepted local portal reply is echoed in the submitting scene-maintenance
  turn, inside the ordinary 100 ms output pacing slot. Refused replies add no
  accepted input or success echo; their truthful local feedback is also urgent.
  Scene readiness is separate from physical display presentation.

### Errors

Every tool failure is a tool result with `isError: true` whose text is
`{"code":"ZONE_NOT_FOUND","hint":"no zone subtitles; known: notification-area, subtitle"}`.
Only an unusable request (bad JSON, unknown method or tool, missing or
unknown PSK) is a JSON-RPC error.

- The message isn't repeated. The hint names the next call.
- A portal argument refusal names the field and its limit: `portal id is
  1..128 bytes`, `display_name is 1..128 bytes`, `portal key is 1..128
  bytes; omit key to append` (`INVALID_ARGUMENT`), and `portal publish is at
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
use of that image through `StaticImageRef` in a zone allowing static images.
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
| `tools/list` | 4,418 | 692 | 655 | ≤ 900 |
| Discover (default scene) | ~430 (`list_zones`) | 194 | 126 | ≤ 150 |
| Zone publish | ~197 | 90 | 39 | ≤ 80 |
| Four-option notification ask + returned answer + ACK | — | 273 | 114 | ≤ 120 |
| Four-option notification ask-and-wait (`notification_choice_wait`) | — | 129 | 77 | ≤ 90 |
| Four label-only options ask-and-wait (`notification_choice_labels`) | — | 117 | 65 | ≤ 85 |
| Widget publish | ~168 | 73 | 22 | ≤ 80 |
| Portal: attach+publish+hold, poll, ack, clear | ~575 over 5 round trips | 343 over 4 | 137 over 4 | ≤ 250 |
| Discover (unheld `production.toml`: 6 zones, 2 widget instances, 2 dock surfaces) | n/a | 320 | 244 | ≤ 250 |
| Error | up to ~212 | 101 | 45 | ≤ 60 |

All rows use canonical flow version 4 and `tiktoken-rs` 0.12.0
(`o200k_base`); the canonical gate requires two byte-identical final-source
measurements. The implementation PR records owner decisions on changes to
flow bytes or ceilings. The owner-approved progress and copy baseline measures
2,749 model-visible bytes and 635 tokens. The typed reply schema raises
`tools/list` to the approved 2,806 model-visible bytes and 647 tokens
(2,908 wire bytes and 684 wire tokens).
Naming the dock surface in `tools/list` ("Zone/widget/dock from
hud_surfaces", "Widget/dock: typed params") moves it to the approved 2,826
model-visible bytes and 655 tokens (2,928 wire bytes and 692 wire tokens). The
other canonical flows keep identical bytes. Adopting `[dock] accepts =
["progress-bar", "countdown"]` in `production.toml` in place of `main-progress`
and `main-countdown` moves fresh unheld production discovery from 882 to 872
model-visible bytes and 245 to 244 tokens (wire 1,171 to 1,161 bytes and 321 to
320 tokens), within the 250-token ceiling (pending owner acceptance at review).

- `notification_choice` publishes Ship/Hold/Skip/Open, activates Skip through
  `SceneGraph::activate_notification` (the shared pointer/keyboard producer),
  polls the retained `hud_input` answer and acknowledges it; all three calls
  count toward its 120-token ceiling.
- `notification_choice_wait` asks the same question with `wait_ms:30000` and
  `ttl_ms:0` and returns the accepted Skip in its only call, without polling
  or ACK. `notification_choice_labels` uses label-only actions with
  `ttl_ms:30000`, so the card leaves with the wait, and returns
  `"action":"Skip"`; the calibration freezes the scene clock so the reply's
  `expires_in_ms` is byte-stable.
- The calibration also runs an over-limit notification publish
  (`notification_action_limit_error`) and holds its `result_text` to the
  60-token error ceiling.
- Default reply fields (`reattached`, `pending_input`, `remaining`) stay
  byte-identical, and outcome receipts (`clipped`, `unread`, displaced items)
  are omitted on every canonical flow. Only a reply that reports them grows:
  `"unread":N`, or about one token per clipped field.
- The fixture signals shared activation through a local readiness pipe outside
  MCP; answers and ACKs still pass through the real MCP handler. Its ordering
  does not promise success under external scene contention.

The portal flow takes 4 round trips in the canonical fixture because the
first poll has nothing to ack; in a steady loop each `hud_input` both acks
the previous items and polls, so poll+ack is one round trip.

`integration` `poc_acceptance` checks model-visible counts on the POC
acceptance flows (`docs/scope.md`), run end to end against `production.toml`.
Its fresh, unheld discovery budget is the production row above: <=250 tokens,
retaining model-owned parameter names, bounds and actionable occupancy hints.
The live-state POC fixture envelope is 285 tokens: the unheld baseline plus a
40-token allowance for holdings and portal state. It is not a promise for
arbitrary numbers of live portals; required state fields are never dropped to
fit the unheld baseline.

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
