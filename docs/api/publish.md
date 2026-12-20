# Publishing with `hud_publish`

[API overview](../api.md)

**`hud_publish`** `{surface*, content | params, ttl_ms?, delay_ms?, key?, wait_ms?, status?, expects_reply?, display_name?}`

For a one-shot notification with actions, add `wait_ms` (default 0, clamped to
55000). The card is admitted and rendering wakes before the call waits; the
absolute wait includes admission and `delay_ms`. An answer returns in this call
as `action:"<callback_id>"`. A typed reply adds `text`, and a human × returns
`action:"dismiss",kind:"dismiss"`.
It is consumed only after the reply is encoded and needs no ACK. A cancelled
call releases its reservation and leaves accepted input in the ordinary FIFO,
with the same retained id on repeated `hud_input` polls. Other card answers and
portal replies stay queued; a concurrent `hud_input` cannot steal the reserved
answer. Acceptance uses the scene's monotonic clock: an answer accepted before
this deadline stays reserved even if the request resumes later; a press at or
after the deadline goes to ordinary input. HTTPS link presses do not fabricate
a callback answer. Post-admission scene acquisition uses the remaining wait
window, or 500 ms when that is longer; contention past it returns the existing
bounded `INTERNAL` error with a `retry hud_input` hint, releasing the
reservation without consuming input.

An unanswered card removed during the wait returns `gone:"expired"`,
`"replaced"` (same key, active or pending), `"displaced"` (contention), or `"cleared"`.
`gone:"expired"` is returned when the card is actually removed, which a press
in progress can delay; after an ordinary reply, that press's answer arrives
through `hud_input`. These endings
never queue an additional displacement event: a trim during an armed wait
returns `gone:"displaced"` and nothing reaches `hud_input`. If the wait ends while the card
is still admitted, the reply has the ordinary shape with `expires_in_ms`
recomputed at return; a later answer uses `hud_input` and ACK normally. Passing
`wait_ms`, including 0, for a widget, a portal without `expects_reply:true`, or
an action-less notification returns `INVALID_ARGUMENT` without publishing
(portals return hint `wait_ms on a portal needs expects_reply:true`). Waiting
counts as finite agent activity, with the same cancellation and idle semantics
as a `hud_input` wait.

For a portal publish with `expects_reply:true`, `wait_ms` (default 0, capped at
`min(wait_ms, 55000, 50000)` = 50000 ms, leaving a 10 s margin inside the stdio
adapter's 60 s deadline) claims the first reply typed into that portal and
accepted (`Input.at_us`) at or after the call was accepted. Pre-queued replies
are not claimed and remain counted in `pending_input`. Reservations are keyed by
`(agent, scope, portal)`. Only one wait per portal is armed: a second `wait_ms`
publish to an already-armed portal returns at once with the ordinary reply.
While armed, a concurrent `hud_input` excludes the claimed reply from `items`
and `remaining` (other portals and card answers stay queued). When a reply
arrives in time, the call returns the ordinary portal reply plus
`"reply":"<text>"`, consumed once the reply is encoded and never delivered by
`hud_input` (no ACK needed); a client cancel before encoding leaves the reply
queued with its stable id. At the deadline, or if the owner closes the portal
mid-wait, the call returns the ordinary reply with `pending_input` as of return
(the next publish after a close still reports `reattached:true`, and later
replies use `hud_input` with an ACK). Pausing agents before the call refuses
with `SAFE_MODE_ACTIVE` without arming a wait; pausing during an armed wait
keeps waiting. Releasing the session scope ends the armed portal wait at once
with `gone:"cleared"`.

- Zone: `content` is a string, or a typed object for structured zones
  (`notification` with optional `title`, `body`, integer `urgency` 0–3
  (default 1), optional `progress` and optional
  `actions: [{label, callback_id?|url|copy|reply, role?}]`). Progress is a finite
  number from 0 through 1. The card draws a thin track in `color.outline.variant`
  and fills it in `color.primary`, independent of urgency. Omit progress to
  leave the space available. A same-key update moves the fill in place.
  An invalid value returns `INVALID_ARGUMENT` with
  `notification.progress must be a number in 0..1` on either plane.
  An action can specify a callback, an HTTPS URL, local clipboard text or a
  callback that opens a soft-wrapped multi-row reply field (growing from 1 to 4
  visible rows, clamped to the display, then scrolling vertically; `Enter`
  submits a single paragraph with no embedded line breaks).
  On MCP, an action with no target defaults to a callback whose id and answer
  are its label, byte for byte. MCP requires a non-empty label. A supplied MCP
  callback id must be non-empty. Supplying multiple targets rejects with
  `INVALID_ARGUMENT` and hint `action needs one of callback_id, url, copy or reply`.
  In MCP, an explicitly empty target string still counts as present.
  A label-only action whose label equals another action's callback id on the
  same card rejects
  with hint `notification.actions[<i>] label repeats actions[<j>]; add a
  callback_id`; a label-only `dismiss` rejects with
  `notification.actions[<i>] label dismiss needs a callback_id`. Two explicit
  equal ids stay accepted. A label shared with a link or copy action is accepted.
  `role` is optional and MCP-only: `"destructive"` marks an irreversible
  callback answer (explicit or label-only). Any other value rejects with
  `notification.actions[<i>].role must be destructive`. A link, copy or reply
  action with a role rejects with `notification.actions[<i>].role needs a callback action`.
  The theme draws a destructive action's label and outline in
  `color.error` (on caution and error cards the label keeps that tone's text
  color and the outline is the cue), never filled at rest. The **primary**
  action is the first action that is not destructive: it is the filled button
  and the answer chord's initial focus, so put the answer you recommend first.
  It is never taken automatically. A card whose actions are all destructive
  has no primary. gRPC actions carry no role.
  An empty MCP URL gets `action url must be https`. On gRPC, plain-string
  `callback_id` and `url` defaults count as absent. The gRPC `progress` and
  `copy` and `reply` fields preserve presence. gRPC requires exactly one
  target and uses the same target hint when every target is absent.
  URLs must parse as HTTPS with a non-empty host and
  contain at most 2048 supplied UTF-8 bytes; every URL failure uses
  `action url must be https`. No network probe is performed. Both planes
  validate the whole payload before immediate admission or deferred scheduling.
  Clipboard text must contain 1 through 2048 UTF-8 bytes. An empty or
  oversized value returns `action copy must contain 1 to 2048 UTF-8 bytes`.
  A NUL character returns `action copy cannot contain NUL` because Windows
  clipboard text ends at the first NUL.
  Pressing a copy action writes the text locally and shows `Copied` or
  `Copy failed` in the button for about 1.2 seconds. The card stays with its
  current expiry and no item reaches `hud_input`. The answer chord's digit
  performs the same copy and returns focus. A card with only copy or link
  actions is eligible for ordinary stack trimming.
  Use `{"label":"Other…","reply":"describe"}` for a short typed answer.
  Both planes allow one reply action per card with a nonempty label and
  callback id. A reply makes the card an unanswered question until it is
  answered or removed. Activating the action opens a local one-line field.
  Enter sends 1–280 UTF-8 bytes. Escape clears a selection first. The next
  Escape collapses the field and restores focus. Reopening that card restores
  its draft. A focused field with text defers card expiry. Leaving the field
  after the original deadline expires the card immediately. Replacement,
  clear, trim and dismissal discard the draft.
  Both MCP and gRPC accept at most 4 mixed actions
  (`MAX_NOTIFICATION_ACTIONS`); excess actions reject the whole publish with
  `INVALID_ARGUMENT` and hint `notification allows at most 4 actions`, before
  admission or scheduling. Notification actions form a choice card: four equal
  cells when every shaped label fits; any overflow stacks all options at full
  width. Layout uses the owner's font, theme, scale and action metric tokens,
  and unchanged frames reuse the publication's measured geometry. The title,
  body and action labels end in a visible ellipsis when they overflow their
  bounds. Later controls keep their positions. Hover an ellipsized field for
  180 ms by default or focus it with the keyboard to open the full text nearby. The
  panel flips at the display edge and keeps the source button clear. It
  scrolls within its own bounds and closes on pointer leave, focus loss or
  Escape. Fitting text opens nothing. Keep long instructions in chat or
  another reading surface. The zone's whole-card visibility bounds still apply.
  `type` may be
  omitted; the runtime infers it from what the zone accepts. For notifications,
  a nonempty `key` addresses one card within that zone and authenticated
  publisher. Matching publishes replace the active card in the same slot before
  capacity admission, with fresh content, expiry and activation identity;
  the zone's enter motion does not restart. Every admitted keyed notification
  publish (immediate or delayed) also cancels that publisher's not-yet-presented
  notification publishes with the same key in that zone, leaving no wake for an
  emptied batch; an armed `wait_ms` on a cancelled pending publish returns
  `gone:"replaced"` (with nothing reaching `hud_input`), while keyed `hud_clear`
  keeps `gone:"cleared"`. Sibling keys, other publishers' identical keys,
  unkeyed publishes and non-notification content in mixed zones survive. Keys are exact, case-sensitive UTF-8,
  at most 256 bytes: no trimming, normalization or truncation. Missing or
  empty keys preserve existing notification behavior. Other content retains
  its existing merge-key policy. Supplied notification urgency must be an integer 0–3; only
  omission defaults to 1. `status_bar.entries` must be a non-empty object
  whose every value is a string; an empty string removes that entry.
  Notification TTL belongs at the publish's top-level `ttl_ms`; an inner
  `content.ttl_ms` is rejected with a hint to move it.
  Activating a callback action queues its unchanged `hud_input` callback once and
  immediately disables all controls on that exact publication. A destructive
  action activates only after a press (pointer, Enter/Space, or its chord
  digit) is held for `notification.action.hold.ms` (default 600, integer
  0–3000; 0 turns the hold off): a `color.error.container` fill sweeps across
  the button (shown at once when Windows animations are off; on a card whose
  fill it would not stand out from at 3:1, such as the error card, the pair
  inverts to a `color.on_error.container` sweep under a
  `color.error.container` label; only the swept part of the label takes the
  sweep's label colour, the rest keeps its resting colour) and the action
  fires once when the hold completes, without waiting for release; an armed
  `wait_ms` returns it then. Releasing early, the pointer leaving the button,
  capture loss, key-up, Esc or another key, HUD keyboard-focus loss or safe
  mode ends the hold with no callback and the fill drains over
  `motion.state.ms`; hide-all, or the card being replaced, cleared or
  expiring, ends it with no callback and no drain. Key repeat is ignored. Frames are drawn only during a hold or its drain.
  A card an agent puts under a resting pointer (published there, shifted
  there by another card's publish, trim or expiry, or replaced by key with
  different action labels) ignores pointer presses on its actions and × for
  `notification.press_guard.ms` (default 400, integer 0–3000; 0 turns it
  off; Windows animations off leave it unchanged) and until its enter motion
  ends: no pressed fill, answer, dismiss, link launch, hold or queued item,
  and nothing tells the agent. While guarded its controls show no hover fill
  and the cursor stays the arrow; when the guard ends under a still pointer
  one wake brings both back. A dropped press restarts the interval, but a
  guard never lasts more than five intervals (2 s at the default) from when
  it began. Each agent-caused shift starts a fresh guard, so in a busy stack
  a card under a resting pointer can be re-guarded; moving the pointer off
  the card ends a guard, and the keyboard (answer chord, Tab, Enter/Space) is
  never guarded. A pointer that moved onto a card, the re-layout after the
  owner's own answer or ×, and a same-key update that keeps the action
  labels start no guard. Runtime identity
  keeps same-tick publications and replacements independent without changing
  their wall-clock timestamps or TTLs. The chosen button keeps its pressed fill during the finite `motion.exit.ms` fade
  (`motion.exit.easing`); zero exit duration removes it instantly. Explicit
  clear, expiry or replacement finishes the local presentation without another
  callback or a human-X record. Owner hiding removes its pixels/input while
  leaving the finite lifetime intact. `hud_hold` cannot prolong an
  answered card's exit. Waiting cards add no timer, countdown or periodic
  reshape/repaint; existing Stack TTL fade is the only waiting time cue.
  Bare Tab/Shift+Tab joins visible notification controls at the content focus
  cycle's wrap boundary in the order ×, Go to when shown, then publisher
  actions. Cards
  placed on several displays are visited in the one stack order they would
  draw in on a single display (unanswered questions first, newest first);
  stepping onto a card on another display moves keyboard focus to that
  display's overlay window. HUD keyboard
  focus loss to another app clears card focus even when the pointer is over
  another overlay; moving keyboard focus between HUD monitors preserves it.
  Enter/Space uses the same exact-publication activation as pointer release.
  Publication never activates an OS window or steals editor focus. Only the
  owner's press on Go to may activate one matching window. Escape, completion
  and removal release local card focus. Panel and shell routing retain precedence.
  Link actions use that same pointer/keyboard operation and exact live
  publication plus zero-based action index. A link leaves the card, lifetime,
  hold and controls in place (ordinary Tab focus also stays): no callback, readiness event, human-X or
  chosen exit is produced. Per publication/index, accepted launch attempts
  are limited to one every 2 monotonic seconds, including failures; other
  buttons/cards are independent, and retirement removes the transient state.
  The runtime sends the parser-serialized encoded URL (including encoded IDN
  host/path) to an unlocked dedicated Windows COM worker using
  `ShellExecuteExW` verb `open`, without a shell command or event-loop wait.
  Non-Windows logs a no-op. Failures log operation/error without the URL and
  leave the card unchanged. Native permission, focus/cancellation, owner
  hiding and safe mode still govern activation. A trailing
  `notification.action.link_mark` (default ↗) shares the resolved action font,
  color and scale; layout reserves its shaped width separately from the
  clipped label. Browser foreground and card-stays behavior remain a
  separate Windows owner acceptance check.
  Press feedback is local: a counted press shows "Opening…" in the
  button's label box within a frame, then "Opened" or "Couldn't open" (in
  `color.error`) for `link.feedback.ms` (default 1500), then the label
  again. A worker that cannot start shows "Couldn't open" at once and does
  not count. "Opened" means Windows accepted the request, not that the page
  loaded. The worker reports once through a completion flag and one wake; a
  handoff that never returns keeps "Opening…" without a timer. A refused
  repeat inside 2 s changes nothing, the newest press replaces older
  feedback, removing the card clears it, and keyboard activation (Enter,
  Space, an answer-chord digit) shows the same states. Nothing reaches the
  agent.
- **Go to session (Windows).** A card's caption row gains **Go to** if a
  one-shot lookup at presentation finds exactly one visible, unowned,
  uncloaked, non-tool top-level window from `[runtime].go_to_apps`. The
  caption uses the scoped session's `display_name` or folder label at publish
  time. Matching ignores case and HUD-added duplicate suffixes and requires
  the full label or phrase in the window title, bounded by title ends or
  characters outside `[A-Za-z0-9._-]`. Unscoped or gRPC cards, alert banners
  without a caption row and labels cut at 32 bytes have no Go to control.
  The card presents immediately and the result stays fixed until replacement.
  A click or Enter/Space on the focused control repeats the lookup; the control
  reads Switching… only if still pending after `notification.goto.switching.ms`
  (default 150). One
  matched window can be foregrounded and restored from minimized to its own
  placement. The card, its TTL and its actions stay, and success clears any
  saved foreground for the card keyboard visit. Digits still pick publisher
  actions. A missing or ambiguous target or a refused switch shows a local
  cue for `notification.goto.feedback.ms` (default 1200), with one attempt
  per card every two monotonic seconds. Activation sends no `hud_input` event.
  Windows Terminal exposes the active tab's title. A tmux session can raise
  its matching terminal window and cannot select a pane. A session with no
  visible window on the HUD machine has no match. A local SSH terminal can
  match when its title carries the label. Set
  `CLAUDE_CODE_DISABLE_TERMINAL_TITLE=1` to keep a shell's folder-based
  title, which also turns off Claude Code's conversation titles and status glyph.
- `zone:ambient-background` draws its fill or image at most
  `opacity.ambient.max` (0.9 by default) opaque, so the desktop under the
  overlay always shows through.
- Widget: `params` is the typed model parameter map. The owner sets gauge
  and progress-bar `fill_color` and status-indicator `theme` through the
  existing `[[tabs.widgets]] initial_params` config. Owner values survive
  model publishes, clear and expiry. `tooltip_visible` is runtime-only; config
  overrides and agent writes reject it. Gauge/progress `severity` is
  `info|warning|error`: info uses the owner fill or `color.primary`, warning
  uses `color.caution`, error uses `color.error`; the gauge colors its ring
  arc and card hairline by severity.
  For LatestWins, Stack and MergeByKey, omitted model fields in a partial
  update retain values from the same namespace, exact key, lease and preclaim
  origin; supplied fields win. The stored publication retains them too, so
  occupancy and later peer cleanup restore the same values. Other identities
  do not seed that record from shared instance values. Replace keeps only the
  latest ordinary model map; the deadline snapshot rules below remain separate.
  Unknown audience values reject the bundle with its name, parameter and
  allowed audiences. Hidden parameter errors name owner-set/runtime-set;
  `fill_color` errors direct agents to severity. Enum errors list allowed values;
  wrong-type/f32 errors state the expected type/range. F32 values must be finite and
  within the declaration's inclusive bounds (including one-sided bounds).
  Both MCP and gRPC reject out-of-range values rather than clamping them.
  MCP colors are exact `#RRGGBB` strings or `{r,g,b,a?}` objects: RGB are
  required numeric channels in 0–1, alpha defaults to 1 only when absent,
  and supplied alpha must also be numeric in 0–1. Both planes reject
  nonfinite/out-of-range RGBA. Config bundle byte-array defaults are a separate
  loader format, normalized before admission.
  Configured HUD startup resolves
  the selected theme and config overrides once; MCP publishes use its
  `motion.state.ms` duration without adding a tool parameter. gRPC publishes
  retain their explicit `transition_ms`. Both planes snap to 0 while
  Windows "Show animations" is off (see the OS motion layer under
  [design tokens](themes.md)). A positive duration eases f32 and
  color params from what is on screen; enum and string params and a widget's
  first appearance snap. Simplified degradation snaps and stops transitions.
  The runtime wakes only until the transition lands. A zero duration cancels
  an older transition, including a repeated target, and snaps to the newest
  value. Standalone unconfigured MCP servers retain zero duration. Changing
  the selected theme takes effect at config load/restart; live theme reload
  is separate work. Zone enter/exit durations use the resolved motion tokens
  unless explicitly overridden by zone policy, and Stack TTL fades use the
  exit duration/curve without extending authoritative expiry; a card held by
  a press in progress is drawn fully shown until that press ends.
  Shipped bundles also include `countdown` (`ends_in_ms`, `label<=24`,
  `severity`), `kpi` (`value<=12`, `label<=24`, `trend=up|down|flat`,
  `severity`), `elapsed` (`started_ms_ago`, `label<=24`, `severity`: the
  countdown's card, counting up), and `stepper` (integer `step` 0..12,
  integer `total` 1..12, `state=active|blocked|done`, `label<=24`). Production
  config exposes `countdown` alongside `progress-bar` in `[dock]` instead of
  declaring an owner-placed `main-countdown` instance; elapsed, KPI and stepper
  are available for owner configuration. A fractional count is rejected; a step above total
  fills every dot; the current dot uses primary/caution/success for active/blocked/done.
  These four draw a 360×76 dp card with no tooltip canvas. Hovering the card
  for 180 ms reveals the full label over the whole card (up to two
  `type.body.m` lines at `type.body.m.line_height`, covering the value row
  while shown) only when the visible label is clipped; a fitting label is
  never repeated. Saved geometry whose displayed aspect is nearer the
  older 360×124 canvas than the card is read as the card that canvas drew:
  the old canvas is fitted into the box as before and its top 76/124 kept, so
  the card stays put on any display. The config file is not rewritten, and
  the next move or resize saves the card rect.

  `deadline` appears in discovery as `deadline<=24h`. Send integer relative
  milliseconds 0..86400000 (`ends_in_ms` in the countdown bundle); gRPC uses
  the `deadline_ms` integer oneof, never the f32 oneof. Both planes reject
  negatives, fractions, overflow and wrong types with that bound in the hint.
  The runtime snapshots the absolute wall deadline when content actually
  presents, including a late delayed drain. A label-only republish under the
  same publisher/key preserves it; explicitly resending the duration resets it.
  Remaining time rounds up: `125 min` → `2 h 05`, `30 min` → `30 min`,
  `90 s` → `1:30`.

  A deadline declared `deadline_counts = "up"` appears as `elapsed<=24h`: the
  same integer milliseconds 0..86400000 (gRPC `deadline_ms`), read as "started
  this long ago", with the same snapshot, republish and reset rules and that
  bound in every refusal. One publish such as
  `{"surface":"widget:<instance>","params":{"started_ms_ago":0,"label":"Tests"}}`
  keeps running with no further call. Elapsed time rounds down, so it never
  shows time not yet passed: `0:00`…`1:59` (each second), `2 min`…`59 min`,
  `1 h 00`…`23 h 59` (each minute), then `1 d 00 h` onward (each hour); at
  `99 d 23 h` it holds and stops waking, and a backwards clock step shows
  `0:00`.

  Only a visible published countdown or elapsed timer schedules its next
  display change: for a countdown, minute granularity above two minutes and
  second granularity in the last two minutes; at `0:00` it retains severity
  and stops waking. Hidden, cleared, absent and safe-mode countdowns and
  elapsed timers schedule no wake; showing or resuming draws the current
  time once.
  Safe mode freezes widget publication TTL and the owner's auto-clear allowance,
  while the absolute countdown keeps passing; resume displays current wall time.
  An already accepted delayed widget stays pending through safe mode, without
  an overdue retry wake. The queued publication presents after resume. Its
  deadline snapshot and relative TTL start at that presentation.
  Hover remains runtime-local. SVG `threshold` bindings compare f32 `>= k`
  into opacity 0/1; optional `attr_min`/`attr_max` in 0..1 select below/above
  outputs for mutually exclusive dot branches, without an expression language.
- Portal: the first publish to `portal:<id>` attaches (`display_name` is
  optional). Omit content for a bare attach or status-only update.
  `content` appends only the new output text; `status` labels agent activity
  (`active` or `degraded`), and `expects_reply` arms the composer. `key`
  replaces the newest output
  with the same key (progress lines). Portals are per agent: another agent's
  `portal:<id>` with the same id is a separate portal. Within one agent, a
  portal id belongs to the session that attached it until it detaches or the
  runtime reclaims it; another session's publish is `NOT_ALLOWED` naming the
  owner's label, and attaching after a reclaim reports `reattached: false`
  (it is that session's first attachment). Fresh expanded portals
  request 1440×1080 logical dp, scaled by the display's px per dp
  (`runtime.px_scale`) before fitting each dimension to the primary display's
  work area and centring it there (the taskbar-excluding area on Windows; the
  whole display elsewhere), subject to the existing scaled legibility minima.
  At scale 2 that is 2880×2160 px before fitting. Fitting adds reading room at the same base font; compact
  portals remain 420×96. Existing live geometry and saved overrides retain
  their current ownership and are not rescaled. Owner visual acceptance of the
  portal size is still pending, separate from the portal theme migration.
  The native unread badge counts newly appended output units until the viewer
  reaches the measured OUTPUT tail. Render batches, keyed replacements and
  viewer replies do not inflate it; backscroll without new output keeps it clear.
  Scrolled above the tail, the jump pill reads "↓ N unread" while output is
  unread and "↓ Latest" (no count) at zero unread; either jumps to the tail
  when clicked. At the tail the pill's background, label and click target
  disappear together. The pill changes only when the viewer crosses the tail,
  so an idle scrolled-back portal schedules no repaint.
  Closing the drawer preserves live sessions until clear, expiry or disconnect.
  Transcript prose wraps at the theme's reading measure
  (`portal.transcript.max_measure_px`, 720 dp in the built-in themes) while
  code blocks and their backgrounds span the full pane width.
  OUTPUT is readable in place (hud-ljhku.2). Markdown `[text](url)`, `<url>`
  and bare `https://` URLs become links only when the URL is HTTPS with a host
  and at most 2048 bytes; other links render as plain text and are never
  activatable. Only link text is drawn; hovering shows the target host in a
  pill and an underline, and the cursor is an I-beam over text, a hand over a
  link and an arrow elsewhere. A link opens on release when the pointer
  moved within the system drag threshold (`SM_CXDRAG`/`SM_CYDRAG`; 4 px off
  Windows), through the same browser handoff as card links, once
  per 2 s per link; a double-click opens it once and selects nothing; a
  press-drag on a link selects instead, and Shift+click on a link extends the
  selection without opening it. While the pressed link is hovered or
  focused, its hint pill shows the card links' press feedback ("Opening…",
  then "Opened" or "Couldn't open") in place of the host; "Opened" means
  Windows accepted the request, not that the page loaded. Dragging selects text
  (double-click a word, triple-click a paragraph; dragging from a double- or
  triple-click extends by whole words or paragraphs on either side while keeping
  the original unit; holding a selecting drag above or below OUTPUT scrolls
  every 50 ms by `1 + floor(distance / line height)` lines capped at the
  viewport line count, stopping on re-entry, release or transcript end;
  Shift+click or Shift+drag extends from the selection anchor or last plain
  press in that OUTPUT without opening links); the selection keeps its bytes
  across appends and head trims (it clears once its text is trimmed or
  rewritten) and stops follow-tail until it is cleared. Ctrl+C copies the
  selection as plain text (CRLF line breaks on Windows); Esc or any press
  outside OUTPUT clears it, and hovering a fenced code block
  shows a Copy button that copies the block. Tab from a focused composer moves
  through visible links and Copy buttons (Enter/Space activates, Shift+Tab off
  the first returns to the composer); the focused stop survives new output
  while its text and target remain. OUTPUT reading focus (hud-ohgc9.4) means
  the HUD holds the keyboard for a portal, the caret is not in its composer,
  and an OUTPUT selection exists, a link or Copy stop is focused, or the
  portal tile is focused. An OUTPUT selection takes reading focus from the
  caret, so Home, End and Ctrl+A act on OUTPUT until the selection is cleared.
  With reading focus, Ctrl+A selects all retained OUTPUT of that portal, Home
  scrolls OUTPUT to its first retained line, End to the tail (as jump-to-latest
  does), and PageDown/Space and PageUp/Shift+Space page down and up by one
  keyboard page. Space on a focused link or Copy stop still activates it,
  paging keeps the focused stop or selection, and a key that moves nothing
  draws no frame. With the caret in the composer these remain text keys
  (including Ctrl+A on the draft). With only the portal tile focused, PageUp/PageDown also
  still deliver the tile's existing ScrollUp/ScrollDown command; otherwise
  none of this reaches the agent: no `hud_input` item, no MCP or gRPC change.
- Omitted zone `ttl_ms` uses 60000, except a notification with actions uses
  the owner's live `[runtime] answer_window_ms` (default 60000). An explicit
  `ttl_ms` always wins, including 0 (held until cleared); the owner window is
  a default, not a cap. The accepted publication stores one absolute expiry,
  counted from presentation, and both `hud_publish` and `hud_surfaces` report
  it as `expires_in_ms`, including any delay. A later setting change does not
  retime active or already-scheduled cards. Two exceptions apply to answer-window
  cards (actions present, no explicit `ttl_ms`, including URL/copy-only cards):
  first, a card is not removed while a pointer press that began on one of its
  controls before its expiry is still down; it leaves when that press ends, at
  most 5 s later, and the reported `expires_in_ms` does not change. Second,
  answer-window time counts only while you can see the HUD (not while you are
  away: locked, disconnected, asleep, or the console display off; dimmed counts
  as on, and a Remote Desktop session ignores the console display): an
  answer-window card published or coming due while away is held unpresented like
  a delayed publish (key replacement and `hud_clear` act on it before return)
  and presents in arrival order on return with its full answer window (questions
  placed on the active display then, URL/copy-only cards on the notification
  display; stack trim and `displaced` receipts apply), while a visible one
  freezes its remaining time and resumes on return. Agents see no new field:
  `hud_publish` reports `expires_in_ms` as the answer window (including any
  delay), an armed `wait_ms` still returns at `wait_ms` with the ordinary
  deadline reply and a post-return answer arrives through `hud_input`, and
  `hud_surfaces` reports a frozen card's remaining time. Explicit `ttl_ms`,
  `hud_hold`, and action-less cards keep their own schedule unchanged; away
  focus loss never fires a reply field's blur expiry (including on explicit-TTL
  reply cards).
  Widgets are durable unless given one. A widget's owner-set "Clears after" limit
  (`[[tabs.widgets]] auto_clear_ms`) caps every publication, held or not, at
  that long after it was published; `hud_publish`, `hud_hold` and
  `hud_surfaces` report the capped expiry. On a portal, an optional `ttl_ms` holds the
  portal atomically with this publish, with the same semantics as `hud_hold`.
  Safe mode preserves a healthy portal's remaining idle allowance and finite
  hold; an indefinite hold remains held. Publishing and holding during pause
  return `SAFE_MODE_ACTIVE`, with no replay buffer. Input polling remains
  available and refreshes real activity without double-counting pause time.
  Input expiry, existing orphan grace and the maximum scene suspension continue.
- `delay_ms` (zones and widgets, ≤ 300000) holds the content until then (invariant 1);
  the expiry counts from presentation, and `ttl_ms: 0` holds a delayed
  publish until cleared just like an immediate one.
- Returns `{"ok":true,"expires_in_ms":8000}` when a TTL is set. Portal
  publishes also return `reattached` (true when this call replaces a
  runtime-reclaimed portal) and `pending_input` (all unacked items `hud_input`
  would return for the caller's scope: queued replies across all live portals in
  scope plus unclaimed or delivered-unacked notification callbacks, typed
  replies, human-`×` dismisses, and displaced receipts, excluding answers
  claimed by an armed `wait_ms`). First attach,
  live update, and attach after explicit clear report false. A portal publish
  adds `unread:N` when N output units the viewer had not reached existed
  before this publish; it is omitted at zero. The response
  describes the completed publish; it does not echo content.
- `clipped` reports text the renderer would cut, measured at admission with
  the drawing shaper, current design tokens and display geometry, as an
  object from field name to the number of characters (Unicode scalar values)
  of the sent string that are drawn, not counting the ellipsis:
  `{"clipped":{"body":58},"expires_in_ms":60000,"ok":true}`. Notifications
  report any of `"title"`, `"body"` and `"actions"` (a label wider than its
  button). The action count is the shortest drawn prefix among the cut labels.
  It stops before the ellipsis and before the original label's first line break.
  Widgets report the string parameters set in this call whose drawn text
  overflows the widget. A status-bar publish reports
  each entry it sets whose value is cut, by entry key, measured against the
  merged bar as it draws right after this publish (0 when the full bar does
  not draw that entry; removals and values that fit report nothing; a cut
  entry key is not reported). The first N characters of what
  was sent always fit; a rewrite of N characters usually fits, but glyph
  widths differ, so it may report again. The field is omitted when everything
  fits, so replies are unchanged byte for byte, and never appears for
  stream-text zones or portals. It also rides on wait replies (`action`,
  `gone`, deadline). React by shortening to the count, or by moving detail
  behind a link action. A HUD built before this shape returns a list of the
  cut field names instead.

  An immediate notification uses the bounds and scale of the display where
  it draws at admission. Delayed notifications use the notification zone's
  display for this estimate because their placement is decided at presentation.

Notification action buttons use the runtime's shared draw/label/hit geometry
and design tokens. Hover and press feedback is local and ephemeral (pressed
wins over hover); it sends no `hud_input` record. Leaving the owning window,
losing focus/capture, release, clear, expiry, replacement, and dismiss remove
transient feedback. Only a matching intentional press/release on the same live
publication activates its callback. The existing
[`poc_notification_action_reaches_hud_input`](../../tests/integration/poc_acceptance.rs)
checks independent Approve/Reject, repeated polls, ACK, and publisher isolation.
This source contract is separate from Windows owner acceptance of held feedback.
