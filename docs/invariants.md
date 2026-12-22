# Invariants

The contracts that must survive every refactor. Each states the rule, its reason, and one anchor;
an invariant without a test is a gap to close, not a suggestion. Lessons from former doctrine and
RFCs (`pre-reset-2026-10-02`) live here. Behavior changes update the affected contract and anchor in
the same change; source/headless anchors run in CI, while Windows visual/feel acceptance is separate.

## 1. Arrival time is not presentation time

Content carries its own timing: TTL/`expires_at` disappears unattended without the agent returning,
and `present_at`/`delay_ms` is never shown early. That separates a HUD from a dashboard: one call
can say "show this for 8 seconds." Any admitted keyed notification publish (immediate or delayed,
MCP or gRPC) cancels that publisher's not-yet-presented notification publishes with the same key in
that zone, leaving no wake for an emptied batch; an armed wait returns `gone:"replaced"` (keyed
clear keeps `gone:"cleared"`), while other keys, publishers, unkeyed and non-notification items stay.

Action notifications with omitted expiry use the owner's live saved answer window (default 1 min).
MCP explicit `ttl_ms` (including held 0) wins; gRPC absolute expiry then positive TTL wins.
Admission snapshots one absolute deadline for immediate and scheduled content; panel changes affect
only later accepted publications, never existing cards. `hud_publish` and `hud_surfaces` report
that stored lifetime including delay; the setting never polls or wakes the renderer.

Exceptions for answer-window cards (actions, no explicit expiry): (a) a card stays while a pointer press
begun on a control before deadline stays down; its own activation (release or completed destructive hold)
is accepted, any other ending (release elsewhere, cancel, or 5 s past deadline) expires it at once (hover
and keyboard focus never hold; explicit expiry, replace, clear, trim, and `hud_hold` win). (b) Exception:
answer-window time counts only while the owner can see the HUD — the Windows session is unlocked and
connected (at the console or over Remote Desktop), the machine is awake, and, at the console, the display
is on (dimmed counts as on). An answer-window card due while the owner is away is held unshown and gets
its full window on return; a shown one keeps its remaining time. Explicit expiry always wins (arrival
order, return placement/trim, `hud_surfaces`, move-11 reply pause: `power_broadcast_parse_covers_display_states_short_payload_suspend_and_resumes`,
`owner_away_truth_table_and_overlapping_causes`, `wts_six_codes_drive_session_lock_and_scene_answer_window`, `lock_aware_answer_windows_hold_freeze_and_resume`, `lock_aware_unlock_flushes_in_arrival_order_with_placement_and_trim`, `lock_aware_reply_pause_precedence`).

Zone/widget Hold accepts full u64 ms with saturating duration/expiry arithmetic (positive TTLs never wrap;
0 stays indefinite; widget owner caps apply). Waiting choice cards add no timer or periodic layout work.
Choosing a callback retains that publication only for its finite local exit, disables controls, and cannot
be prolonged by hold; clear, expiry, replace, dismiss, and hiding prune focus/feedback without an answer.
Admin `holdings`/`warnings` are content-free, nonblocking snapshots behind `admin_guard` (separate from
`hud_surfaces`/agent snapshots): they never renew, apply, or sweep content, advance portal liveness,
consume input, or wake rendering; omissions are explicit and due records stay `cleanup_due` until cleanup.
Admin `GET /admin/status?cost_only=1` reads monotonic cost counters and OS process/DXGI/timer metrics
directly without sleeping, locking scene/hub, running `WINDOW_STATE_PROBE`, spawning blocking tasks, or
waking rendering; per-display presents count primary and secondary successes individually by stable
`displays[].key` across disconnect/reconnect while `raw_mouse` wakes stay separate from `wakeups.main`.

- `REQ-INV-001`: Arrival time is not presentation time — anchor: [`poc_zone_notification_ttl_disappears_unattended`](../tests/integration/poc_acceptance.rs)

## 2. Three message classes, kept distinct

Transactional (create, lease, release: reliable, ordered, acked), state-stream (content updates:
reliable, coalesced, latest wins), and ephemeral (pointer moves, hover, scroll: droppable on lag).
Mixing delivery semantics drops authoritative commands or stalls interactive feedback on backlog.

Accepted human notification events use a per-publisher FIFO with retained-until-ACK ids and no
oldest-first eviction. Publisher = agent + MCP session (unscoped calls and gRPC are the agent's own
session), isolating FIFOs and key slots per session. Input stays until ACK or explicit session
release (`DELETE /mcp` or the 64-session bound, when no consumer can exist; explicit release so §4
does not apply). Destructive scene transfer has no cancellation point before retained commit.
Callback and runtime-authored human-× kinds stay distinct; coalesced readiness wakes carry no
record ownership. These in-memory guarantees claim no crash durability or gRPC action transport.

An armed `hud_publish wait_ms` reserves only its exact admitted publication over that FIFO.
Accepted callback/human-× wins before local removal; replacement, expiry, stack trim, and clear
latch only the first unanswered terminal reason. Wait deadlines are classified at scene event
acceptance in its monotonic clock: an early answer keeps its reservation until encoding or cancel
even if dispatch resumes late, while an event at/after deadline cannot acquire it. Busy
post-admission scenes cannot extend the wait (bounded contention returns the input-state error and
releases ownership for polling). Reserved input is consumed after reply encoding with no
intervening await; cancel before encoding or deadline release returns it to stable-id
`hud_input`/ACK. Other publications and portal input keep their ownership. An armed portal `wait_ms`
reserves only the first reply to that portal accepted after the call, consumed after reply encoding
on the same rule. Delayed scheduling keeps
a private admission identity without wire/origin changes, and waiting wakes rendering before
awaiting input without idle polling.

Full notification stacks trim the oldest card that is not an unanswered question on both planes
(only an all-question stack drops its oldest question). Shared regular-stack layout presents
unanswered questions first, newest-first per group, using admission's predicate across drawing, hit
regions, keyboard order, and operator geometry (answered, expired, URL-only, link, and copy cards
have no question priority); fixed-height zones may omit later cards but never put a retained
question behind status cards, and alert banners keep severity order. A trimmed, unanswered,
unexpired card queues one `displaced` FIFO item for its publisher unless an armed wait on that card
takes it (expiry, clear, and same-key replace queue nothing). Receipts stay capped at 1/key and
`DISPLACED_RECEIPT_CAP` (5)/publisher, dropping only older receipts, never accepted human events.
Scene rollback rolls back terminal debt and queued receipts; readiness callbacks run after unlock.

A notification key names one exact-byte slot per zone and authenticated publisher: replacing
retains position and enter progress with fresh publication id; selective clear removes only
matching active/delayed items, preserving sibling keys and foreign publications. Activation
snapshots its optional key before removal, and its FIFO record and stable ACK id survive replace,
clear, and expiry; reused keys are not generation nonces (allowing stale cancel, never stale
answer), and the broker owns per-request callback routing. Hover/press is ephemeral runtime state,
never entering the FIFO or changing ACK ownership; one live matching callback activation yields one
callback (unclicked, foreign, replaced, and stale controls yield none). A card arriving under a
resting pointer drops presses on its controls for `notification.press_guard.ms` (up to five restart
intervals) with no hover and arrow cursor; moved pointers, keyboard, and owner re-layout are never
delayed, and only a guarded card under pointer arms a wake.

Each notification action has one resolved callback, HTTPS URL, local copy, or typed reply target,
validated on both planes before mutation/scheduling; all kinds share the four-action cap. MCP
targetless actions with a non-empty label default to a callback named by that label (rejecting
duplicate callback ids or `dismiss`; explicit empty strings count as present); gRPC treats empty
callback/URL strings as absent and requires a target. Multiple targets (either plane) or missing
target (gRPC) fail with `action needs one of callback_id, url, copy or reply`. URLs require a
parsed HTTPS host and `<= 2048` supplied UTF-8 bytes; copy requires `1..=2048` UTF-8 bytes without
NUL. Each card can open one typed reply field, soft-wrapping locally across up to four visible rows
while submitting a single paragraph with no embedded line breaks; only submitted replies reach the
publisher FIFO (callback id + committed text) or a claimed wait (consumed after encoding).
Resident-origin replies use the agent's unscoped MCP namespace; scoped replies stay with their session.

Optional notification progress is finite in `0..=1` on both planes (same-key updates keep slot and
enter timeline). Copy activation resolves the exact live card/button, writes after releasing scene
guards, preserves card/expiry, queues no input, and updates only finite local feedback. Pairing
card Copy and × are owner-local chrome on release: never take focus or reach an agent/scene, and ×
closes only its code. Full-text reveal follows painted ellipsis geometry, preserves card/button
bounds, exposes no text in admin geometry, and arms one dwell deadline only for a hovered eligible
field. Links resolve by exact publication/publisher/zone and action index (never label/callback
text); permitted pointer/keyboard activation leaves card, lifetime, hold, and controls intact and
queues no input, readiness, human-×, or chosen exit. Transient monotonic 2 s per-button debounce
stamps before launch (including failure) and retires without timer/repaint; safe mode, native
permission, and local cancellation fail closed. Parser-encoded targets leave all scene/shared
guards before a dedicated COM/ShellExecuteExW worker so blocking never stalls scene/frames; opener
failures neither expose URLs nor change chrome. Press feedback ("Opening…", then
"Opened"/"Couldn't open") is one main-thread slot inside existing control bounds (worker sets
completion flag and wakes loop once, result has one deadline, unreturned handoff arms nothing,
never moving hit geometry or reaching agents). Local pointer/command processing keep feedback and
focus ownership; portal input stays in its retained-until-ACK MCP queue, and scroll feedback and
frame coalescing never wait on a resident input feed.

- `REQ-INV-002`: Three message classes, kept distinct — anchor: [`action_presses_are_delivered_until_acked`](../crates/tze_hud_mcp/src/server/tests.rs)

## 3. The runtime owns the screen; the human override always wins

The runtime alone controls layering, chrome, focus, capture, and overrides; agents state intent and
never see or address chrome, so human control holds even when an agent misbehaves or hangs.

Visible zone publications traverse Background, Content, then Chrome, ascending by zone name inside
each layer across flat geometry, rounded SDF shapes, and text, independent of registration or map
seed. Zones keep publication, urgency, and slot order; owner-hidden zones contribute no drawing or
controls; primitive-pass boundaries still apply (not an atomic per-zone composite). Overlapping
notification controls pick the later-painted zone first while keeping per-card control order;
keyboard tab order stays ascending by zone name, and runtime close/jump controls keep priority.

Safe mode and dismiss work without agent cooperation even when agents are hung; updates during
pause are rejected, not buffered (freeze promise removed, owner 2026-10-07). Shell state exposes no
portal identity or transcript; subsequent portal publishes attach fresh after reclaim and report
`reattached: true`; agents cannot publish attached/detached or availability as status labels;
discovery includes caller-owned scheduled zone holdings. Global pause (`[runtime].safe_mode_hotkey`,
default Ctrl+Shift+F12) runs on the network runtime, never the winit loop or an agent; Windows tray
Pause uses the same panel task and safe-mode control even when another app owns the chord, and
Resume closes the panel. Native icon and WTS state share the display-watcher window/thread and
schedule no idle frames. Agents never see the panel (except a portal's native `unread`, below).

Windows overlays start hidden and require `WS_EX_NOACTIVATE` and `WS_EX_TOOLWINDOW` with
`WS_EX_APPWINDOW` clear before first show; the native observer preserves them across extended-style
changes including hit-test changes. Overlay close leaves the runtime running; tray Quit and dev
window close shut down normally. `WM_MOUSEACTIVATE` keeps ordinary clicks local without activation;
an accepted composer or panel text-field hit, or starting a portal OUTPUT selection (for Ctrl+C),
explicitly takes focus outside scene guards. Each explicit take records one outer external
foreground (nested primary/secondary takes preserve it); a keyboard answer or outer Esc returns
focus only while an installed HUD HWND owns foreground and the saved origin is live; user app
switches win, and a sent reply retains composer focus. Notification publication never activates an
OS window. Pressing Go to activates one eligible whole-title-token match without choosing
position/size: presentation lookup only decorates the card, while a press repeats lookup through
the exact-publication input guard and local 2 s limit; queued keyboard presses need an installed
HUD foreground window, a newer foreground app cancels handoff, successful activation clears saved
return focus, replaced/expired cards cannot activate from a pending lookup, and neither queues input.

The fourth owner chord (`answer_hotkey`, Ctrl+Shift+F9) pins the newest rendered unanswered
question card, or else the newest waiting portal's composer, reopening a drawer closed with × on
that conversation (no target is a no-op; safe mode still captures input). Digits 1–4, arrows,
Tab/Shift+Tab, and Enter/Space never retarget stale publications or leak text/repeats/releases to
an editor; URL digits keep the 2 s limiter and card
lifetime; chord hints reserve geometry in both states. Esc removes only the innermost selection or
nested card/control state before outer exit and never drops draft text; owned HWND handoff retains
card focus, external loss cancels it; a running panel yields to an explicit answer request only
after a question is found, without restoring origin underneath. Activating a reply action focuses
the inline field on its display; the compositor publishes the drawn caret position for native IME
placement, committed text enters the card's local draft, and Esc clears selection, then collapses
the field, returns focus, and keeps that card's draft. Safe mode suspends editing/submission; a
focused nonempty field, or one opened by a press that held the card past deadline, defers expiry
without changing original deadline (leaving after deadline expires the card); replace, clear, trim,
and dismiss drop its draft. Notification controls join bare Tab/Shift+Tab at the owner's boundary
(× then live actions, Enter/Space via the exact-publication path of pointer release); publishing
never steals focus or activates a window, hidden/stale/chosen controls cannot answer, focus loss
preserves the editor, quarantines consumed key releases, and settles deferred cleanup before a
Character event.

A matching human notification × removes that exact publication locally and queues one typed dismiss
for its owner (callback auto-removal, TTL, and clear never impersonate human ×). Accepted portal
input and truthful rejection feedback bypass output pacing once in the submitting maintenance turn;
ordinary agent output keeps 100 ms cadence. Notification feedback clears on leave, release, cancel,
or capture loss, cannot outlive clear/expiry/replace/dismiss, retries terminal cleanup on scene
availability (never polling), and invalidates geometry only on flag change; agents cannot hold
chrome state or turn cancellation into an action. A destructive action (MCP `role:"destructive"`)
never fires on one click, Enter, Space, or digit: it fires once only when held for
`notification.action.hold.ms`, and nothing answers automatically. Hold is local until completion;
release, leave, capture/focus loss, another key, hide-all, safe mode, clear, expiry, or replacement
end it with no callback, and a held key cannot act on another card. The first non-destructive
action is primary (filled; answer chord's initial focus).

Zone grips move the zone slot for the runtime session; effective scene policy feeds draw, text,
layout-cache, and hit consumers. Moves/reset change only geometry readiness (unchanged stays idle)
with no Zone agent event, tile creation, or disk override; clear, expiry, chosen exit, and
publisher replacement retain placement. Existing gestures may finish on an empty live slot; new
Down needs a shown live handle, while hidden zones, removed/replaced definitions, or lost window
allocations cancel without resurrection. Capture stays pinned to the press window, deferred Up
settles once on availability without re-enqueueing, Reset restores defaults in-session, and fresh
bootstrap retains IDs with defaults. Hover-only move pills follow painted notification hover bounds
without body/corridor capture; grip feedback uses `zone_slot_layout.iter_visible` to enclose
occupied slots only (not reserved capacity) without altering geometry/admission. The single-item
Reset menu publishes one frame-resolved paint/action/capture rect clamped to its display with a
separate prepared text renderer sharing the font system/atlas (above plate, below safe-mode/system
chrome, no stale glyphs after close); menu Down/Up and captured moves stay local requiring matching
menu/window identity, using deadline/availability wakes rather than polling. The pointer is a hand
exactly where a primary press would act on a HUD control from the last frame's rects (answered
cards and card controls in safe mode keep arrow), outranking the drag handle's open hand and
following controls appearing/leaving under a resting pointer on the next turn without polling;
`/admin/status` `cursor` reports applied shape (`null` while click-through leaves pointer beneath).

Portal rendering is native scene data and no wire message carries a node, so no agent can mark a
hit region as a composer. Expanded portal text leaves its backdrop to the pane rather than emitting
zero-alpha flat fills that erase it in overlay REPLACE (across Normal/Simplified/recovery and
drag). The generated composer installs separately from its render tree: hover/press tint the
expanded input pane or collapsed background before fade/alpha conversion (transparent panes gain no
simplified fill), and nonempty local feedback patches advance geometry epoch without waiting for
caret blink or invalidating content caches (unchanged moves stay idle). Composer edits stay local;
accepted submissions alone atomically enter input and native reply history (empty Enter,
whitespace, Esc, unknown tiles, and rejected submits add neither input nor readiness). Blur and Esc
keep each composer's nonempty draft (unfocused draft drawn without caret, reported by length only;
peer drafts never displace it; removed nodes cannot revive saved text); no Escape key/command
reaches an agent while a composer is active, and focus and unsent draft survive portal re-renders
(one composer node across root replacements). Native INPUT history and OUTPUT scroll independently:
typing/submit resets only INPUT, a busy lock retains post-edit reset in keyboard FIFO without
replaying edit/reply, wheel and keyboard preserve arrival order via pointer FIFO, and appends
retain OUTPUT reading anchor and fixed pane scissor from the full wrapped paint buffer (unchanged
layouts schedule no frame; unique visible lines keep identity across rolling head trim, ambiguous
lines keep clamped pixel position). Pointer-down on tile text/background focuses that tile and
blurs its composer (keeping its draft), enabling Ctrl+Shift+Arrow resize from OUTPUT while keeping
composer text selection. Native `unread` accumulates new output units across render batches (keyed
replacements and viewer replies add none); reaching the measured OUTPUT tail acknowledges only the
installed ordinal for that attachment (racing publishes stay unread; backscroll cannot restore read
count; identical shaped content still reconciles newer ordinals). MCP reports the same native
`unread` (omitted at 0) on `hud_surfaces` and publish replies — the one owner-approved exception to
"agents never see the panel" and §10 (owner 2026-11-22); reading neither renews liveness nor
schedules idle repaints. For first-class portals scrolled above the tail, the jump pill shows
"↓ N unread", or a countless "↓ Latest" at zero unread; at the tail its fill, label and hit target
hide together, changing only when the viewer crosses the tail (opaque default above OUTPUT glyphs on
a separate bounded text layer, clipped by higher-z cards). Header drag yields to that tile's runtime
close control while empty header space and legacy grips keep dragging.

Control panel Clear and Unpair apply the same override at agent scope: Clear revokes every live
lease the agent holds (in any state) with its tiles, removes all its zone/widget publications
(leased or not), drops scheduled content, and reclaims its portals without waiting on the agent
(next publish is served and portals reattach). Unpair first removes its PSK hash from `agents.toml`
(refusing new auth and mid-flight gRPC handshakes at registration), drops its gRPC session handlers
wherever they wait, waits for them to end, then clears. `agents.toml` writers serialize, re-read,
and keep comments and hand edits. Dock row × applies the same override at session scope, releasing
what that scope holds without revoking leases and ending the scope.

Notification capture delivery (source proposal; Windows owner acceptance separate):
The UI-thread observer retains per-installation/per-press cancellation history
until the corresponding application edge is delivered. Every delivered left
edge consumes its receipt before control-panel routing, including panel-owned
presses and releases that never reach the scene. This prevents a panel click
from leaving history that disables the next notification action. Normal native Up and
valid synthesized release activate once; cancelled or retired-window edges and
late Up do not impersonate an action. Callback code borrows no scene/runtime
owner and forwards native messages; local feedback cleanup uses the existing
settle and lock-availability continuation, rendering only after actual mutation.
Cancelled Zone drag feedback remains unsettled until pruning acquires the scene
and reconciles all remaining device gestures. A busy prune borrow reports a
deferred turn even when earlier chrome cleanup already consumed its pending flag;
the existing scene-availability wake retries it. Other devices keep their active
Tile feedback; cancelled late releases cannot move, persist or activate anything.
The existing runtime `action_button_hover_and_press_are_local_and_frame_only_on_change`
and `portal_resize_state_pruning_preserves_live_and_cleans_removed_tiles` parents
cover the split-borrow lock miss and both busy owners.
No new idle poll or timer is introduced. Ambiguous completed/active receipts,
mismatched history or bounded-admission failure pause notification actions.
The existing between-turn settle boundary resynchronizes history only after
cancellation reaches the scene, retained pointer edges drain while still inert,
and no recorded native delivery or application edge is active. It keeps cancelled
receipts until their matching application edges arrive: winit may still have
buffered those events during an earlier handler. Fault-era or queue-overflow
native edges retain bounded per-install cancellation debt; that window remains
inert until their application delivery drains it. Counter exhaustion stays
fail-closed. Recovery keeps old presses cancelled and preserves monotonic
installation/frame identities; stale Down/Up cannot borrow a fresh press's
receipts, including after reinstallation. Once cancelled delivery debt drains,
a complete fresh press can act without restarting.
Deferred pointer buttons retain their original notification authorization;
replay also checks current permission, so denied old input cannot inherit a
later press's receipt while the scene is busy.
Recovery neither installs a missing observer nor bypasses registration/receipt
bounds. Faulted, unobserved, full-queue and safe-mode notification buttons show no hover or
press feedback; drag handles keep their independent feedback. Valid reentrant
histories may trigger that availability limit; its frequency has not been
measured. Unrelated pointer input continues, and this source model does not
replace held-press/release owner proof.

- `REQ-INV-003`: The runtime owns the screen; the human override always wins — anchor: [`poc_override_safe_mode_wins_with_hung_grpc_agent`](../tests/integration/poc_acceptance.rs)

## 4. Resident termination releases only its own publications

Local portal attachments and internal lease owners keep orphan grace and restoration rules: a
disconnected lease holds content through grace and expiry reclaims it without agent help, clearing
only publications under that lease, never the agent's whole namespace.

An orderly MCP handoff keeps only live primaries with unchanged pairing and
grants. Session IDs and input IDs retain their owners. Restoration cannot
extend content lifetimes, convert a hook approval to a primary question or
answer a card. A pending wait belongs to its original connection. See
[scope transfer tests](../crates/tze_hud_mcp/src/server/tests/scopes.rs)
and the `restart` gesture.

A resident stream ends on transport termination, explicit close, receive timeout, or unpair.
Cleanup clears only active and scheduled zone/widget publications still owned by that origin,
aborts pending uploads, and returns admission capacity, so a crashing or reconnecting client
neither leaks stale UI nor wipes unrelated sessions sharing the pairing. Other streams, MCP, newer
replacements, and independently leased content keep their lifetimes; reconnects open fresh origins
via `SessionInit` and republish state. No public scene snapshot exposes an origin or scene nodes.

- `REQ-INV-004`: Resident termination releases only its own publications — anchor: [`grpc_termination_clears_owned_publications_without_touching_peer`](../crates/tze_hud_protocol/src/session_server/tests/invariants.rs)

## 5. Leases hold time; safe mode pauses it

Every lease has a TTL and expires on its own; safe mode pauses the TTL clock and keeps lease
identity, and resume continues it, neither expiring healthy leases nor replaying stale updates.

Healthy portal attachments keep remaining idle allowance and finite hold (including those awaiting
first paint; indefinite stays indefinite). A genuine input poll during pause refreshes its own
portal normally without also crediting elapsed pause on resume; repeated transitions are no-ops.
Output updates are rejected, never buffered. Input TTL, finite poll ownership, prior orphan grace,
and maximum scene suspension still expire; blocked render/cue work waits until resume without
retries. Widget publication TTLs and owner auto-clear allowances also pause without moving their
publication timestamp; countdown/elapsed deadlines are absolute wall time (they keep passing,
retain last pixels without retries while paused, and refresh on resume). Already-accepted scheduled
widget publications wait through pause without an overdue wake or materializing under a suspended
lease; on resume their deadline and relative TTL start at presentation, while new updates stay
rejected. Fresh zone/widget Hold is refused before mutating active/pending publications, expiries,
scene version, or leases (including requests queued behind pause at the scene lock or a suspended
MCP lease with a stale pause flag). Resident termination and terminal lease cleanup (including
max-suspension revocation) still clear their active/pending publications during pause while
preserving other owners' queued work. Completed gRPC sequences replay cached results without
retiming; finite and indefinite Hold work again after resume.

Safe mode pauses agents, leases, TTLs, and widget countdown/elapsed clocks globally across all
displays, but visual dimming and pointer capture apply only to the open control panel's display
(panel scrim in live frames; safe-mode overlay when omitted from `/admin/screenshot`). Every other
display stays undimmed and click-through: existing surfaces stay visible in their last state
without intercepting pointer, wheel, or focus events, and live previews from the control panel
render on target displays without dimming or stealing desktop focus. When safe mode is active
without an open control panel (`panel_display == None`), no display is dimmed or scene-captured;
standalone runtime system cards keep their layering above content.

- `REQ-INV-005`: Leases hold time; safe mode pauses it — anchor: [`test_ttl_excluded_during_suspension`](../crates/tze_hud_runtime/src/shell/safe_mode.rs)

## 6. Degradation changes drawing, never state

Under load the runtime switches to Simplified rendering (downscaled textures, opaque fills, snapped
animations); it never hides tiles, revokes leases, or mutates the scene, shedding visual cost
without corrupting state or ownership. Enforced structurally: `DegradationController` has no scene
access and `CompositorDegradationPolicy` carries no suppression set.

Widget dock overflow follows the same rule: when display or scale changes shorten the column,
bottom rows stop drawing and appear in `/admin/status` `dock.overflow`, but no publication is
removed, updates keep landing, and rows return with room. Caption-only roster rows follow the same
rule: excess sessions summarize in the last fitting slot (`+N sessions · k waiting`) and
`/admin/status` `dock.roster` lists undrawn rows without removing any scope or publication.

Optional plan counts belong to one primary session. They precede the roster label
so long names can ellipsize. Counts survive folding, overflow and status changes.
Count-only updates preserve the mark, its age and its expiry deadline, including
an already expired done mark. An empty snapshot, /clear or scope release removes
the counts. Siblings never supply them.

The roster accepts one pending instruction of at most 512 UTF-8 bytes per
opted-in primary turn. Draft, press and Send refer to that exact scope and turn.
A turn change, clear or release invalidates the old target. Unacknowledged
instructions survive a transient waiter within the turn. A summary, a waiting
row and an idle row cannot accept a line. See
`dock_roster_row_close_release_on_origin_collapse_settle_and_summary_press`.

- `REQ-INV-006`: Degradation changes drawing, never state — anchor: [`significant_degradation_preserves_hidden_tiles_and_opaques_visible_tiles`](../crates/tze_hud_compositor/src/renderer/tile_render.rs)

## 7. Agent-facing caps bound retained work

Every surface an agent can reach enforces ceilings so one agent cannot exhaust memory, GPU, or screen.

Ephemeral spatial callouts (`callout:overlay`) enforce mandatory finite TTL (`1..=30000` ms), caps
(6 per session, 12 global), click-through background layering, safe-mode TTL freeze, owner hide,
and on-demand window-hook arming (`0 -> 1` arm, `1 -> 0` disarm, hidden while target HWND is
occluded or minimized).

gRPC session admission enforces separate resident and guest pools, refusing full pools with a
recovery hint. MCP bounds scoped sessions per agent, releasing the least recently called idle scope
first, or else the least recently called scope overall. Zone admission honors configured
contention, publisher caps, and stack depth (trimming per policy). The widget dock's `max_rows` and
column-fit row count are hard caps on widget rows: needing another row fails `CONTENT_REJECTED`
without mutating state or evicting another session's instance; caption-only roster rows are runtime
chrome outside `max_rows` and never count toward dock capacity or fail a dock publish. Portal
publish bounds payload and retained transcript and coalesces render work at its render interval;
its reply queue bounds count and bytes, refuses overflow, and keeps replies until ACK or expiry.

Resident resource upload enforces runtime-wide texture memory and resource count, per-resource
raw/decoded size, concurrent upload slots, and upload byte rate; rejected uploads store nothing and
release reservations on failed completion or abort while backpressure keeps heartbeats responsive.
Resident raster first grants validate bytes, type, and dimensions under current pairing authority
with storage and CPU admission; equal validated images share one retained pixel allocation and CPU
charge. Immediate and scheduled image admission require that pairing's grant and the zone's
allowlist (static images or block-card `image` blocks on `zone:notification-area` and `zone:pip`),
rechecking authority at due apply and draw encoding; MCP `hud_publish` may perform a read-only
pairing-incarnation-verified `RasterLookup` against rasters uploaded via a same-pairing gRPC
`ResourceUpload*` helper (never accepting inline base64 or MCP uploads). Unpair/re-pair revokes
only that incarnation so old operations cannot affect its replacement, purging resident textures
and finishing armed notification waits. Typed/wire snapshots retain hashes, not raster authority
(restored unanswered block questions render a themed placeholder until replaced); GPU textures
follow budget/degradation policy in the configured layer, isolated from generic tile and icon
caches. Declarative block cards enforce hard caps (`<= 8` blocks, `<= 4,096` deterministic
measured bytes, `<= 1` image block, `<= 16` image-local `0..1` vector annotations, token-only
tones). Internal scene tiles keep structural guards (1024 tiles/tab, 64 nodes/tile).

- `REQ-INV-007`: Agent-facing caps bound retained work — anchor: [`runtime_wide_texture_cap_is_shared_across_agents`](../crates/tze_hud_resource/tests/store_behavior.rs)

## 8. Errors are affordances for the model

Every rejection carries a stable error code and a `hint` telling the model what to do next; codes
are part of the API and do not change silently, saving round trips and tokens.

Typed widget values are rejected rather than silently clamped (e.g., fractional stepper counts are
refused, not floored); invalid mixed updates leave publication and current params unchanged, and
both transports share scene admission. Widget audiences default to model; owner/runtime params fail
before publication, lease, or partial update (including absent gRPC param values). Errors name the
writer, list enum choices or expected type/range, and stay within the 60-token ceiling. Non-model
instance values survive every policy and clear/expiry; only runtime-local hover writes tooltip
visibility. LatestWins/Stack/MergeByKey partial updates keep omitted ordinary model fields in the
exact prior namespace/key/lease/preclaim-origin record while incoming validated values win
(lease-bound origins normalize away; unleased preclaim origins stay separate; no other identity or
shared value seeds it); peer clear, TTL, lease, and origin cleanup restore retained values through
occupancy; Replace's map and deadline snapshot rules are unchanged. MCP urgency and status entries
reject wrong types; notification TTL is top-level only. Successful replies whose text the renderer
would cut report, per cut field, how many characters are drawn so one shortened republish lands
(replies that fit keep their bytes); refusals name the field and limit to fix, with no internal id.

- `REQ-INV-008`: Errors are affordances for the model — anchor: [`test_structured_error_has_hint_field`](../crates/tze_hud_mcp/src/server/tests.rs)

## 9. Time is injected

Anything with a deadline (TTL, grace, degradation windows, expiry, widget countdowns, elapsed
timers) reads an injectable clock (`TestClock` or `*_at(now)`), keeping behavior deterministic and
tests sleep-free. Runtime composition shares one clock across scene, MCP, portal driver, and pause
control before cloning handles. Wall deadlines use `now_us`; monotonic/`Instant` readings serve
only elapsed-time and OS-wait domains, handling divergence, wall rewind, and saturation. The
compositor converts scene deadlines to OS waits via one paired injected wall-time/`Instant`
observation across scene unlock, never resampling host wall time.

A touch grip measures the hold between the supplied monotonic pointer
timestamps. Undated events use the local monotonic clock. A move at 999 ms
still accumulates and the move at 1,000 ms activates the grip if it stayed
within tolerance. A mouse grip and a header band activate on the first move.

An admin screenshot builds and reads back without advancing the last-rendered scene/geometry ledger
or primary presentation counters; ordinary scene changes still present, including after a capture
alongside a failed acquire. A ready signal is a submission notification, not a present receipt: if
encoding defers present, the runtime retains that obligation and waits on that window's encoding
dependency (no other window can hold it up) with zero scene work or compositor generation. The
cursor-only quiet path services ready/deferred images even if raw mouse motion follows; new ready
generations during primary or secondary presentation remain unread for the next turn,
empty/invalidated images retire only the obligation, and unchanged content returns to quiescence.

- `REQ-INV-009`: Time is injected — anchor: [`gpu_building_an_idle_frame_leaves_the_idle_gate_inputs_unchanged`](../crates/tze_hud_runtime/src/windowed/event_loop_harness.rs)

## 10. Owner hiding changes the view, never state

From the control panel the owner can hide portals, zones, widgets, or all of them (Hide all: Alt+H,
hide chord, or tray; also Hide from screen capture for shared screens), clearing the screen
instantly without disrupting running agents or spending GPU/CPU work on invisible content.

Hidden content is not drawn, catches no pointer input, holds no keyboard focus (a focused composer
blurs), and costs no raster or upload work; fades, reveals, and scroll catch-up schedule no frames,
and shown widgets draw their newest values directly. Hidden countdowns/elapsed timers keep absolute
wall time without scheduling display-change wakes, refreshing once when shown. The widget dock
belongs to the widgets class: hiding widgets or Hide all hides its rows, captions, and tooltip
while keeping rows, capacity, and overflow unchanged. Leases, publications, and agents are
untouched and nothing tells an agent (publishes keep landing and draw when shown), with the one
owner-approved exception of a hidden portal's native `unread` count (§3), which keeps growing until
shown and its OUTPUT tail is reached. The hidden set is runtime-only overlay state beside the
scene, never serialized and never in `CompositorDegradationPolicy` (§6); restart shows everything.
While anything is hidden and the panel is closed, a pill at the bottom right of the primary display
names what is hidden and the panel-open chord (or Tray → Open panel if both chords are refused;
tray Hide all/Show all matches Alt+H). A word-by-word reveal hidden mid-way finishes once shown.

- `REQ-INV-010`: Owner hiding changes the view, never state — anchor: [`poc_agents_see_the_same_with_the_panel_open_or_content_hidden`](../tests/integration/poc_acceptance.rs)
