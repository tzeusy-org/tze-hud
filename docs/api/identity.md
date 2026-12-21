# Identity and permissions

[API overview](../api.md)

Identity comes from the PSK. Agents never name themselves, so tool calls
carry no namespace or owner token. Each agent has its own PSK; the HUD keeps
only its SHA-256, in `agents.toml` next to the config file:

```toml
[agents.claude-main]
psk_sha256 = "<64 hex: SHA-256 of the agent's PSK>"
allow = ["zone:*", "widget:gauge", "portal"]
```

Before upgrading an existing `agents.toml`, remove every `tiles` allow entry,
including one mixed with `*`; the new binary rejects it. Preserve agent ids,
PSK hashes, `paired_at`, comments and file ACLs. Choose only the zone, widget
and portal grants the agent needs. Tile-only agents may keep an empty allow
list or be retired. Zone, widget and portal grants do not grant resident gRPC
resource upload access. Through `agents.toml`, only `*` grants the internal
`upload_resource` permission; that name is not a valid allow entry. Resident
input/focus, topology and frame-telemetry feeds are removed regardless of grant.
Choosing `*` widens access to all non-admin surfaces and permissions and must
be an explicit owner decision. There is no alias, automatic migration or
automatic grant widening.

Validate the edited file with the new binary and restart it before reconnecting
agents. An invalid or unreadable `agents.toml` exits strict startup with code 1.
A missing file starts with an empty agent directory; an invalid or unreadable
file does the same only in debug/dev builds with
`TZE_HUD_DEV_ALLOW_INSECURE_STARTUP=1`. An empty directory authenticates no
agents until one is paired.

- The runtime loads `agents.toml` at startup and shares it live between MCP
  and gRPC, so pairing and the control panel's Agents card (unpair, allow
  list) change agents without a restart. Each such change re-reads the file
  and edits it in place, keeping comments and other agents' tables, so a hand
  edit made while the HUD runs is kept. A hand edit takes effect with the
  next change, the open control panel's next refresh (once a second), or a
  restart; one that does not load is logged and the last good file stays in
  force. A hand-removed agent's connected gRPC sessions keep running until
  they reconnect; the panel's Unpair ends them at once. `[agents]` in the config file is a config error.
- **Pairing** (`POST /pair` on the MCP port, no bearer). While no agent exists,
  and after `tze_hud --pair`, the HUD shows a 6-digit one-time code and its
  address on the system card; the pairing chord and the control panel's
  Connect an agent card (see
  [Human chords and the control panel](controls.md))
  show it in a copyable setup prompt instead. A late successfully bound MCP
  address refreshes an already displayed, still-valid startup/`--pair` card,
  preserving its code and original expiration. The owner-only card and update
  toasts use semantic surface/type/outline tokens and rounded SDF geometry.
  The code uses the monospace display role with tracked three-digit groups
  (the underlying six-digit value is unchanged), with the agent's MCP URL
  (`http://<addr>/mcp`, or "this machine, port 9090" before any bind) and optional local
  host metadata below it; an actual blocked firewall verdict adds caution text.
  The complete message fits within the display, including at increased UI scale.
  The standalone card's Copy buttons (on the code and on a bound MCP URL) write
  that exact text on release, without taking focus, and show "Copied" or
  "Copy failed" for `notification.copy.feedback.ms`; its × closes pairing for the
  shown code (that code then answers `PAIRING_CLOSED`; cooldown is untouched).
  The whole card absorbs presses on the primary display; toasts stay
  click-through. A release acts only on the control and card it was pressed on.
  The card never takes keys: its hint line names the bound pairing chord, the
  keyboard route to Connect an agent. System-card content never enters the scene graph
  or MCP discovery/publication surfaces. Failed binds, interface removal
  and gRPC-only changes do not refresh that card. Safe mode hides agent
  content, not runtime chrome: the system card draws above the safe-mode dim,
  and an open control panel, including the pairing chord's Connect card,
  replaces the dim on its own display while the others dim. A shown pairing
  code therefore stays readable while agents are paused. The agent trades the
  code for a key:

  ```
  curl -s host:9090/pair -d '{"agent":"claude","code":"482913"}'
  -> {"agent":"claude","psk":"<64 hex>","mcp":"http://100.x.y.z:9090/mcp","grpc":"100.x.y.z:50051"}
  ```

  The endpoints come from each transport's successful listeners. `grpc` is
  `null` while gRPC is disabled or has not bound yet (including during handoff);
  an MCP bind alone does not advertise the corresponding gRPC address.

  `agent` is `[a-z0-9-]{1,32}`; re-pairing an existing id rotates its key. The
  new agent gets `allow = ["*"]`; add `"admin": true` to also get `admin`,
  except with a code from Connect an agent (`403 NOT_ADMIN`, code not spent). The
  PSK is generated by the runtime, returned once, and only its hash is stored.
  A code is single use and expires after 5 minutes. Five wrong codes replace it
  with a new one; the third such replacement closes pairing for 60 s. Errors:
  `403 PAIR_CODE_INVALID`, `403 NOT_ADMIN` (admin asked with a Connect code),
  `403 PAIRING_CLOSED` (not open, spent, expired, or
  cooling down), `400 BAD_REQUEST`. Neither the code nor the PSK is logged.
- `allow` is the whole permission model. It is checked at publish and claim,
  and `hud_surfaces` lists only allowed surfaces.
- An agent has whatever the allowlist says. There is no capability
  negotiation and no resident principal.
- **Sessions.** `initialize` opens an MCP session: the response carries an
  `Mcp-Session-Id` header (the result body is unchanged), and calls that send
  it back act within that session. Each session of an agent owns its own
  content, holdings, portals and input: `hud_input` returns and ACKs only its
  items and `remaining` counts only its backlog; a keyless `hud_clear` clears
  only its content; `hud_surfaces` marks `held` only for its holdings, lists
  only its portals (with their `unread`), and shows another session's content in a single-occupant
  zone as `busy`; a notification `key` names a slot per session; answers,
  `wait_ms` waits and displaced receipts go to the publishing session; idle
  portal liveness counts per session. Calls without the header are the
  agent's one unscoped caller and behave as before among themselves (scripts,
  gRPC publications); they are a session of their own toward scoped ones.
  Unchanged per agent: the allowlist, budgets (a stack zone's publisher cap
  counts the whole agent), and every human override (Clear, Hide, safe mode,
  unpair act on all sessions). An optional label rides in `initialize`
  `params._meta["tze-hud/label"]`, outside model context: the runtime strips
  control characters, cuts it to 32 bytes on a character boundary (nothing
  left means no label) and suffixes a duplicate live label with the lowest
  free ` (2)`, ` (3)`. A labeled session's notification cards draw the label
  as one ellipsized caption line above the title, in the body type role and
  secondary text colour; the card grows by that line and the text column,
  `clipped` counts and actions below are unchanged. A card keeps the label it
  was published under; unscoped and unlabeled cards, and alert banners, draw
  no caption. The portal tab keeps a separate project set at attachment.
  Scoped adapters send `params._meta["tze-hud/project"]` on `initialize`.
  The paired stdio adapter defaults to the project folder name, using the
  repository name for a checkout under `.worktrees/`. Linked siblings inherit
  their primary’s project. A standalone unscoped client can send the same
  metadata on `tools/call` when attaching a portal. Without project metadata,
  older scoped clients use their session label for the topic and project,
  and unlabeled clients default to the portal id. A portal `display_name`
  sets the topic only. A session's zone `display_name` replaces its label for that
  card and later ones (unscoped zone and all widget publishes still refuse
  `display_name`). `DELETE /mcp` with the header ends the session as an
  explicit release (`202`): its zone and widget content, delayed publishes
  and portals clear, its un-ACKed input is discarded, and its armed waits
  return at once (`hud_input` with its deadline reply, a `wait_ms` publish
  with `"gone":"cleared"`). When the initialize result advertises
  `_meta["tze-hud/adapter-grace"] = true`, the Linux/WSL adapter starts one
  local watcher. It waits on a process descriptor without polling. After
  death and 30 seconds of grace, it sends the authenticated, scoped
  notification `notifications/tze-hud/adapter-dead` with `params.adapter`
  set to zero for the original adapter or its resume nonce for a successor.
  Only a matching primary and its linked sibling are released. The HUD
  checks the nonce and removes the session under the same lock used to
  resume it. A stale notification cannot release a successor. When a
  replacement resumes with `_meta["tze-hud/adapter-confirm"] = true`, the HUD
  stages the new `tze-hud/adapter` nonce as pending (retiring any prior
  sibling and requiring the pending nonce for new sibling links) while
  keeping the committed release nonce unchanged. Only after receiving the
  `initialize` response and confirming that its local watcher registered the
  process descriptor does the replacement send the authenticated, scoped
  notification `notifications/tze-hud/adapter-ready` with `params.adapter`
  set to that nonce (retrying transient delivery failures with bounded
  backoff inside the grace window); the HUD then promotes the matching
  pending nonce under the same lock and ignores stale or mismatched
  confirmations. If the
  `initialize` reply is lost, the replacement dies before arming its watcher,
  or watcher startup fails, no confirmation arrives and the prior watcher
  retains release authority unless a later replacement completes confirmed
  takeover first. Legacy resumes without `tze-hud/adapter-confirm: true`
  rotate the committed nonce immediately and clear any pending nonce.
  Compatible HUD restarts preserve a staged pending nonce alongside the
  committed nonce. Without a successful release, ordinary TTL and portal
  idle rules apply.
  An unknown or ended id gets
  a bare `404` before anything runs; the client re-initializes. The paired
  stdio adapter never sends a tool call without a session: when `initialize`
  returns no `Mcp-Session-Id`, it re-initializes before each tool call or hook
  card and refuses the call until one is returned. An agent
  holds at most 64 sessions; opening another releases the least-recently-
  called one, preferring one with nothing held, as on `DELETE`. Session
  start and end are logged, and `/admin/status` `sessions` lists each primary
  as `{agent, label, holdings}` plus its optional `sibling` entry. A fresh
  `initialize` may pass `params._meta["tze.hud/parent"]` with a live primary
  session id for the same agent. A primary may have one sibling, which takes
  its label at creation, owns its own content and input, counts toward the
  64-session bound and ends when the primary ends. Invalid links return
  JSON-RPC `-32602`. A script that calls `initialize` but
  never sends the header back opens a session it never uses; it shows there
  unlabeled with no holdings, and the bound releases such sessions first.
- `admin` is an operator entry, outside the model surface: it opens
  `GET /admin/status`, `GET /admin/logs`, and `GET /admin/screenshot` on the
  MCP port, and `*` does not grant it. `/admin/status` includes `remote_agents` (`true`/`false`, Network › Remote agents; off lists only loopback in `binds` and reports `tailnet_inbound` `not_applicable`) and `tailnet_inbound` (`state`: `allowed`, `blocked`, `unknown`, `not_applicable`; `reason`, `rule` and `fix` when `blocked`; `rule` when `allowed`, naming the first admitting rule in port order or `null` when the firewall does not filter; `error` when `unknown`; package- and service-scoped rules never count): whether Windows Firewall lets remote agents reach the tailnet bind, and `safe_mode_hotkey`, `panel_hotkey`, `pairing_hotkey`, `answer_hotkey` and `hide_hotkey`
  (each `chord`, `registered`, `error`; `null` when no hotkey is active; `registered: null` while pending): `registered: false`
  means another program owns that chord, or (`error` starting `not bound:`) the config left the hide chord unbound; for `safe_mode_hotkey`, its error names the tray icon's Pause as the independent override (a refused `hide_hotkey` loses nothing else: the startup banner names Hide all in the panel or tray). `capture_exclusion` is `null` off Windows, else `{on, supported, applied, reason, failed}`: `reason` is `null`, `"remote"` or `"unsupported"` while on, and `failed` lists `displays` indexes whose window refused the affinity. The blocked
  firewall `fix` names `tze_hud.exe --allow-remote` with the same listen-port
  overrides as startup; see [the reversible Windows helper](../operations/windows-install.md#remote-agents).
  This policy-derived result is cached for five seconds, not a network probe.
  `/admin/status` `idle_since_ms` is the time since the last presented frame
  (since start before the first); a growing value means the HUD has settled.
  A focused composer's caret blinks at the Windows caret blink rate (530 ms off Windows) until
  the Windows caret blink timeout (`SPI_GETCARETTIMEOUT`, 5,000 ms default, `0` = never time out),
  after which it settles steady solid-visible and schedules zero frames; while actively blinking
  treat `idle_since_ms >= 300` as settled, and with Windows caret blinking off the caret is
  immediately steady and presents nothing.
  `os_prefs` is `{text_scale, caret_blink_ms, caret_timeout_ms}`, the Windows text size,
  caret blink half-period (`0` = blinking off), and caret blink timeout (`0` = never time out)
  the HUD is following ([Windows preferences](themes.md)); `null` without a config.
  `GET /admin/status?cpu=0` answers at once with `cpu_pct_2s` null instead of
  sampling CPU for 2 s, for harnesses that poll status.
  `GET /admin/status` also includes a content-free `cost` block, and
  `GET /admin/status?cost_only=1` (implying `cpu=0`) returns only
  `{version, sha, pid, uptime_s, cost}` directly from atomics and OS queries,
  skipping `WINDOW_STATE_PROBE`, `spawn_blocking` firewall/surface probes, and
  scene/hub locks so cost sampling never wakes the renderer or disturbs live
  sessions. `cost` carries `sample_monotonic_us`, `cpu_us`,
  `working_set_bytes`, `private_bytes`, `gpu_local_bytes` (DXGI local VRAM on
  the matched active adapter, else `null`), `threads`, `fine_timer_active`
  (whether `FramePacingTimerGuard` holds `timeBeginPeriod(1)`),
  `timer_resolution_us` (Windows `NtQueryTimerResolution` in microseconds, else
  `null`), `wakeups` (`{main, compositor, raw_mouse, excluded_os,
  excluded_sampler, by_source}` with zero-count keys omitted and `raw_mouse`
  separate from `main`), `presents` (`{total, by_display}` summing actual
  primary + secondary presents keyed by stable `displays[].key` for process
  lifetime while top-level `frames_presented` and `idle_since_ms` stay
  primary-only), `gpu_submissions`, `surface_acquisitions`, and
  `publish_to_present_ms` (`null` until latency histograms land).
  The additive `holdings` and `warnings` fields contain **admin-only,
  content-free diagnostics**. They do not extend `hud_surfaces` or ordinary
  agent discovery. Published text, notification titles/actions/keys, widget
  parameters, transcript/input, session/lease IDs, credentials, paths and raw
  configuration/error detail are excluded from these two fields.

  `holdings` is `{state, sources, agents, omitted_agents, omitted_records,
  omission_reasons}`. `state` is `complete`, `partial` or `unavailable`;
  `sources.scene` is `available|busy|unavailable` and `sources.portals` also
  permits `not_configured`. Each agent group is `{id, surfaces,
  omitted_records}`; each surface row is `{surface, kind, phase,
  expires_in_ms, expiry_kind, count}`. Full canonical addresses use
  `zone:`, `widget:`, `tile:` or `portal:`. Owners come from retained records,
  including agents removed from configuration. Accepted pending zone/widget
  publications count; future tile creations do not. Runtime backing tiles
  are excluded; authenticated hub portals count once. Identical metadata and
  absolute deadlines coalesce into `count`; differing deadlines remain distinct
  even when rounded remaining milliseconds match.

  `phase` is `active|scheduled|suspended|orphaned|cleanup_due|unknown`.
  `expiry_kind` is `content|lease|orphan_grace|suspension_limit|until_clear|
  activity|idle_reclaim|unknown`. Finite remaining time uses the earliest
  applicable production cleanup bound, with positive fractions rounded up to
  milliseconds. Ties prefer content, lease, orphan grace, then suspension limit.
  A retained record already due reports `cleanup_due` and zero until normal
  cleanup removes it; status never sweeps, applies or renews content.
  Suspended lease TTL is paused but its maximum suspension still applies.
  Widget content clocks pause with widgets. Pending relative widget TTL,
  auto-clear and implicit notification urgency TTL depend on actual application:
  they report unknown content expiry until materialized, while independent
  lease/origin bounds remain observable. A live portal reports activity-dependent
  null expiry (`activity`), or `until_clear` for an indefinite hold. A finite
  hold end is not a reclaim deadline. Actual degradation starts the finite
  `idle_reclaim` bound, overriding holds and paused liveness.

  Each source is sampled independently with immediate `try_lock`, releasing
  the scene before reading the hub. Contention reports `busy`, never healthy
  emptiness; counts for unreadable sources are null. This is not a transactional
  cross-source snapshot. Retention is bounded to 64 owners and 256 rows, sorted
  by owner/address/kind/phase/basis/absolute deadline. Owner IDs over 128 UTF-8
  bytes and full surface IDs over 256 bytes are omitted whole. Compact encoded
  `holdings` is at most 49,152 bytes; trimming counts original records, including
  aggregate counts. Omission reasons are `cardinality|bytes|oversize_id|busy|
  unavailable`. `omitted_agents` is exact within the bounded owner set, otherwise
  null when distinct omitted owners cannot be counted. Groups without retained
  rows are absent, with their omissions still reported.

  `warnings` is `{state, items, truncated, omitted_events, omission_reasons}`.
  State is `pending` until the first configured compositor font initialization
  finishes, then `complete`; an absent/poisoned producer is `unavailable`.
  Items are `{source, code, subject, fallback}`: `widget_bundle` failures from
  the actual startup scan/instance creation, and `font` directory/file load or
  requested-role fallback failures from the actual font builder. Codes are
  fixed; subjects are safe configured ordinals or fixed font roles, and fallback
  families are bundled defaults. Warnings are deduplicated per startup, capped
  at 64 retained entries and 16,000 encoded bytes. Dropped warning *events* are
  counted without claiming distinctness beyond that cap; reasons are
  `cardinality|bytes`. Readiness is independent of truncation. Complete empty
  warnings mean both producers finished; later theme changes do not rewrite
  startup history. The combined encoded `{holdings,warnings}` is at most
  65,536 bytes; existing unrelated status fields keep their contracts.

  `portals` (`null` before the windowed runtime starts or while the scene stays
  locked for 100 ms) is read-only portal UI state for out-of-process validation,
  one entry per portal: `s` (`portal:<id>`), `state`, `rect`, `display` (index
  into `displays`), `header_text` (the materialized header node), `panes`
  (`header`, `input`, `output`, `composer` hit region, `close` and
  `unread_badge`, each `{x, y, w, h}` in scene pixels or `null` when unavailable),
  `focus` (`composer`, `tile` or `none`), `hover` (`composer` or `none`),
  `cursor` (`ibeam` over OUTPUT text, `hand` over a link or Copy button,
  otherwise `arrow`, including when the pointer is not over that portal's
  OUTPUT; present for each portal whose OUTPUT is measured), `link_hint`
  (the hovered or focused link's host, or `null`), `selection_chars` (OUTPUT
  selection length, never its text),
  `output` `{first_visible_line, last_visible_line, at_tail, unread,
  writing_caret}` (`writing_caret` observes the compositor's actual trailing
  cursor marker; `at_tail`
  is the follow-tail state new output obeys) and `input` `{at_tail,
  draft_chars}`; the visible lines and `input.at_tail` are `null` while their
  document is being measured. The composer's draft length is reported,
  whether it is focused or kept unfocused, never its text. It is computed per
  request; an idle HUD does no extra work.
  `panes.close` reports the enabled drawer button when its center hits that
  control on the active tile. For a legacy close button it reports the largest
  exposed hit region from the last frame. `panes.unread_badge` is the largest
  exposed piece of the jump pill, including **Latest** at zero unread.
  Read `output.unread` for the count.
  `notifications` and `widgets` share that single bounded scene acquisition:
  both are `null` before the windowed runtime starts or after 100 ms of scene
  contention, otherwise arrays (empty when nothing was drawn). Geometry comes
  from the compositor's last frame, with no diagnostic timer or redraw.
  A notification entry has `s` (`zone:<name>`), `key` (or `null`), `rect`,
  `display` (index into `displays` of the monitor the card is drawn on,
  which for a placed question is its placement), `actions` (`{label, kind, rect}`,
  with `kind` `callback`, `url` or `copy`). A copy action can carry
  `feedback` (`copied` or `copy_failed`). The entry also has the
  `close` rect, `goto` (Go to rect or `null`), `focus` (action index,
  `"close"`, `"goto"` or `null`), `chosen` (action
  index or `null`), `state` (`entering`, `shown`, `exiting`) and `guarded`
  (presses on it are ignored by the fresh-card press guard). Entries follow
  drawn stack order; chosen cards retain their bounds during their exit even
  after their input targets disappear. Ellipsized fields add `reveal_sources`
  with the field name or action index and its painted rect. An open `reveal`
  gives the field, panel rect and whether the text is scrollable or scrolled.
  Card bodies, link URLs and clipboard values are omitted.
  A widget entry has `s` (`widget:<instance>`), its snapped drawn `rect`,
  `display`, `hover_target` (the runtime's declared trigger rect, or `null`)
  and `tooltip_visible` (the current runtime parameter is at least 0.5).
  Non-dock owner-placed widgets also include their drawn `handle` and
  `resize_grip` rects when emitted (admin-only; never in agent discovery).
  A dock instance's entry also has `session` (its row's caption, or `null`
  when unscoped or unlabeled). With a `[dock]` table, top-level `dock` is
  `{rows, capacity, overflow, scale}`: live widget rows, rows the column can
  draw (0 with no display), the undrawn widget rows as `{agent, session}`, and
  the uniform scale factor (`null` with no display). When `[dock] roster` is
  not `"off"`, `dock.roster` adds `{expanded, summary, summary_rect, rows}`
  where `summary` is the collapsed or overflow line (or `null`), `summary_rect`
  is its rect (or `null`), and each entry in `rows` is
  `{agent, session, section, marks, unread, drawn, rect, row_rect, close_rect, reply_rect, reply_send, reply_draft_chars, hue}`
  (`section` is `"widget"` or `"roster"`, `marks` lists active marks
  (`"waiting"`, `"working"`, `"blocked"`, `"done"`), `rect` is the caption block
  or `null` when undrawn, `row_rect`
  is the hover band or `null`, `close_rect` is the trailing `×` rect while that
  row is hovered else `null`, and `hue` is `1..8` when `session_hue = true`
  else `null`). Owner hiding preserves roster membership and layout.
  `reply_rect` gives the painted Reply or Send chip when its center still
  targets the current turn. It is `null` for hidden, stale or covered controls.
  `reply_send` is true for Send. Only then does `reply_draft_chars` give the
  draft length in Unicode scalar values. Otherwise the length is `null`.
  Status omits draft contents.
  Rects use `{x, y, w, h}` in scene pixels, and `display` indexes `displays`.
  `cursor` (top level) is the pointer shape the runtime last applied:
  `arrow`, `hand`, `ibeam`, `grab`, `grabbing`, `ew-resize`, `ns-resize`,
  `nesw-resize` or `nwse-resize`; `null` before the windowed runtime starts,
  and in overlay mode while the overlay is click-through (the app beneath
  owns the pointer).
  `link_feedback` (top level) is the pressed link's local feedback:
  `opening`, `opened`, `failed`, or `null`; never the URL.
  `link_launches` monotonically counts accepted runtime browser handoffs after
  the per-publication/action (card) or per-link (portal OUTPUT) 2 s limit. A failed worker spawn does not count;
  a browser navigation failure does. The non-Windows no-op counts too. Scene
  contention leaves this counter readable. `window_activations` counts
  successful owner-pressed Go to switches and remains readable during scene
  contention. These diagnostics are admin-only;
  MCP/gRPC responses and their token budgets are unchanged.
  `clipboard_writes` monotonically counts HUD clipboard attempts for the
  Connect prompt, the pairing card's Copy buttons, OUTPUT text and notification
  copy actions. The non-Windows stub counts too. `system_card` is the pairing
  card or toast showing (else null): `{kind, generation, rect, controls, hint}`,
  where `controls` maps `code`/`mcp`/`close` to `{rect, feedback}` in primary
  scene pixels (`feedback` is `copied`, `copy_failed` or null) and `hint` says
  whether the chord line shows. It never carries the code or URL text.
  `/admin/status` `displays` lists the overlaid monitors, primary first:
  `{key, name, x, y, width, height, primary, zones, window_state}` in scene pixels (the primary's
  top-left is 0,0; others may be negative) and the zones configured onto each.
  `key` is the `[displays."<key>"]` key (see Configuration); `name` is the OS
  display name.
  On Windows, `window_state` samples `{visible, iconic, topmost, below_normal,
  cloaked}` from the live HWND (`cloaked: null` if DWM cannot report it); the
  whole object is `null` outside Windows or when the window is unavailable.
  `topmost` is the style bit; `below_normal` is the actual z-order: a visible,
  uncloaked window without that style sits above the overlay. Status preserves the
  observed state and queues a no-activate visibility/topmost reassertion on the
  window thread when it drifts. Display changes, system resume, console display
  power-on and session unlock also trigger that check; there is no polling.
  Shell cloaking can remain after reassertion and is still reported. Confirm
  visibility on a virtual desktop by looking at the physical display. DWM
  cloaking, present counters and compositor screenshots are diagnostic signals.
  Ordinary presentation retains an image deferred by an in-flight encode until
  it presents or is explicitly invalidated. Each window registers one coalesced
  encoding-completion wake; this does not create a scene mutation or periodic
  redraw. Ready images also bypass an unchanged-cursor idle shortcut. A panel
  interaction or another publish is not required to retry that owed image.
  `unplaced_zones` lists `{zone, display, reason}` placements with no overlay
  window, rendering on the primary instead (`display` is the key as
  configured): `reason` is `legacy_key` (a retired Windows enumeration key),
  `not_connected` (no connected monitor matches it), or
  `overlay_failed` when that monitor's overlay surface was lost and recreated
  3 times in a row (it is retried when the monitor is reconnected).
  `/admin/screenshot` returns a PNG of the frame the compositor draws (not an
  OS capture; overlay alpha is as composited) for one display:
  `?display=<i>` indexes `displays` (default 0, the primary; 404
  `NO_SUCH_DISPLAY` for an index not in `displays`, or one whose overlay closed
  since `displays` was read; indexes shift on hot-plug, so re-read status). One render on request, no cost
  while idle, never cached. Capture does not advance the last-rendered scene or
  geometry ledger or the primary acquisition/submission/present counters; an
  unpresented scene change still needs its ordinary frame. One at a time (429 `BUSY`), 503 `UNAVAILABLE` after
  3 s or without a display, 422 `TOO_LARGE` past 8192 px per side, 16 Mpx, or a 32 MiB PNG. It
  is not exposed through MCP tools or gRPC.
  `POST /admin/restart` (POST only; 405 otherwise) relaunches the HUD with its
  own exe and arguments and answers 202 `{"restarting":true}`; the request body
  is ignored. After its first frame, a compatible replacement accepts
  [live primary sessions](../api.md#mcp-tools) before the old process exits.
  A changed or removed pairing or grant list invalidates the old scope.
  The signed updater uses the same handoff. If it does not report within 30 s, it is killed and the old
  process keeps running (`/admin/status` `last_restart` says why). One at a
  time (429 `BUSY`).
  `POST /admin/update` `{"channel":"dev"|"stable"|"v1.2.3"}` (POST only) pulls
  a signed release (see `docs/operations/windows-install.md`). It answers
  `{"up_to_date":true}` when the release is the running build, 202
  `{"updating":true,"sha":...}` once the download verified (the swap and
  handoff continue; `last_update` is `{ok, sha, error}`), 400 for a bad body,
  409 `NOT_INSTALLED` when running outside the install path, 429 `BUSY`,
  503 `UNAVAILABLE` if the worker cannot start, or 502 `UPDATE_FAILED` with
  a generic hint if staging fails. Check authenticated `/admin/status` for
  the outcome. On failure, `last_update.error` names the step and a recovery
  action without including raw log text. The latest failure survives a
  compatible plain restart, including when agents are paused. A successful
  install replaces it with the new build's receipt. A no-op version check
  or a refused request leaves it unchanged. A cold launch clears it.
- The operator's local tools (cleanup, composer paste, SVG asset upload) are
  off the model surface: CLI/config, or gRPC for tooling.
