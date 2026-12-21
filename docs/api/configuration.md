# Configuration

[API overview](../api.md)

The runtime installs its built-in zones independently of configuration. Root
`[zones]` custom definitions and `[[tabs]].zones` are unsupported, including
empty tables or arrays: startup rejects them with `ParseError` and a hint to
remove or correct the field. Remove those obsolete entries rather than
renaming their zone values. Tabs and their widgets remain configurable
(a `[[tabs.widgets]]` entry's `geometry` and `auto_clear_ms` are what the
control panel's Layout card writes);
`[displays."<key>"].zones` remains the supported way to assign built-in zones
to a display. `<key>` is the monitor's EDID key, uppercase, any case accepted:
`<MFG><PRODUCT as 4 hex>-<SERIAL>` (e.g. `DEL41A2-7XK2N13`; the serial keeps
`A-Z 0-9 . _ -`, other characters become `_`), or `<MFG><PRODUCT>` when the
serial is blank. All connected hardware participates in this ambiguity check,
including monitors without an overlay in fullscreen or explicitly sized mode.
When two connected monitors would share a key (same model and
serial, or same model with blank serials), every one of them gets
`@<connector>`: the full PnP device instance id with `\` written as `/`, other
characters outside `A-Z 0-9 . _ & -` as `%XX`, e.g.
`GSM5B7F@DISPLAY/GSM5B7F/5&1A2B3C&0&UID4352`. Windows documents that id as
unique on the system and persistent across restarts. Quote keys:
`[displays."DEL41A2-7XK2N13"]`. A key without the suffix still matches when
exactly one connected monitor has that model and serial, so owners with
distinct monitors never write one. A monitor without a usable EDID identity
(non-Windows, headless, or a failed query), or in a shared set without an
instance id, is keyed by its OS name with a warning. Copy usable keys
from `/admin/status` `displays[].key` or the log's per-display
`display <key> = <name> <w>x<h> @ (<x>,<y>)[ primary]` lines, written at
startup and on every layout change. A configured key that matches no
connected monitor keeps its zones on the primary, never another monitor; the
log warns once per change naming the key, its zones and every connected key,
and `/admin/status` `unplaced_zones` lists them as `not_connected`.

Legacy Windows enumeration section keys (`DISPLAYn`, ignoring case, outer
whitespace and an optional `\\.\` prefix) are ignored even when a matching OS
fallback is connected; their zones render on the primary with
`unplaced_zones.reason = "legacy_key"`.
The nonfatal topology warning supplies the exact current EDID-derived
replacement for a unique usable connected identity, otherwise reports
`not connected` or `identity unavailable`; rename the section only when a
replacement is supplied, and keep nonlegacy OS fallback keys unchanged.

Built-in zone placement, as fractions of the display (1% margins):
`notification-area` is the top-right column (x 75–99%, from y 5.5%);
the production `main-status` badge sits top-centre at x 43.75–56.25%, from y 9%,
clear of the top `alert-banner` strip (nominal y 0–6%) and the left dock;
`pip` sits below it (x 75–97%, y 40–66%). The `status-bar` is a content-sized
horizontal pill at bottom-right, inset by `space.status.margin` (16 dp),
with `size.status.height` (36 dp), `space.status.horizontal` side padding
(14 dp), `type.label.m` text, `color.surface.container.low` at `opacity.surface`
and `shape.full` corners. Named label families use the configured `font.sans` role;
generic mono/serif families select those existing roles. Keys use `color.on_surface.variant`, values
`color.on_surface`; their gap is `space.status.key_value` (6 dp). Entries are
sorted by key with `color.outline.variant` dividers. Each entry is bounded by
`size.status.entry_max` (240 dp); overflowing key/value text is ellipsized and
a suffix that cannot fit the available display region is hidden. Measurement and
painted text also honor the existing `max_truncation_input_bytes` profile budget;
an omitted field suffix is marked by an ellipsis. The empty bar
draws nothing and has no drag handle. Explicit owner `key_icon_map` SVG icons
remain supported at `size.status.icon`; unmapped keys are text only.
Dragging clamps the drawn pill and translates its maximum layout region with it;
the region size remains available for later publications. When content grows,
the pill moves inward as needed to stay within its assigned display; shrinking
restores the short-content placement. Measurement capacity is bounded by the
display dimensions, rather than the intersection with the translated region.
Text, dividers, icons and drag bounds share that final rectangle. Geometry and
styling remain runtime-owned. `subtitle` and
`alert-banner` are bottom- and top-anchored zones. The subtitle draws a centered,
content-hugging pill within its zone: at most `size.subtitle.max_width` (1280 dp
in Tonal Glass and Blueprint — 50% width at 4K/150% and 67% at 1080p, clamped to
the 80% zone), with `space.subtitle.horizontal` / `.vertical`
padding (20 / 10 dp), `shape.l` corners, `color.surface` at `opacity.scrim`,
and the `color.outline.variant` hairline (`stroke.border.width`).
`type.caption.display` drives size, line height and weight; text uses
`color.on_surface`. Caption families use the configured font roles (`font.sans`
for named sans families; generic mono/serif keywords select those roles).
Long text wraps at word or glyph boundaries and clips or ellipsizes within
that same pill. Reveal frames keep the committed publication's measured bounds;
unchanged publications reuse layout, including the drag handle's bounds. Above
the profile's `max_truncation_input_bytes` threshold, pill measurement uses the
same head- or tail-anchored whole-source-line viewport window as truncation.
This avoids shaping invisible transcript history; it does not split a giant
single source line or impose a strict byte cap on individual lines.
`space.subtitle.bottom` is the default zone's 48 dp bottom inset. All logical
sizes follow the zone monitor scale × `ui.scale`.

Classic retains its legacy 28 / 39.2 / 600 outlined caption, with a transparent
pill (`opacity.subtitle = 0`), 8 / 10 dp padding and the existing zone-wide
measure (`size.subtitle.max_width = 0` removes the cap). Other themes use `opacity.subtitle = 1`; this multiplier can hide the
pill without changing the shared scrim role. `stroke.subtitle.text` and
`color.subtitle.outline` control the optional text outline. The retired
`typography.subtitle.*`, `color.outline.default` and `stroke.outline.width`
keys no longer style subtitles. Owner policy overrides still win.

The optional `[dock]` table turns on the [widget dock](#widget-dock):
`accepts` (widget bundle type ids, at most 6), `max_rows` (default 16,
1–32; a hard cap on widget rows, invariant 7), `auto_clear_ms` (1 ms to 1 h, default 900000 = 15 min), `roster`
(`"collapsed"` default, `"expanded"`, or `"off"` for caption-only session rows)
and `session_hue` (boolean, default `false`, optional 3 dp `color.session.1..8`
swatches on captioned rows). Each accepted type must load from
a bundle and pass the row-shape rule: its natural height (its dock
presentation's, if it has one) is at most 4/3 of `dock.row.height`, so it
draws at 75% or more of its designed size. An unknown type, a seventh entry
or a failing type (the gauge or status-indicator) is a config error naming it
and, for the shape rule, the height limit. So is a countdown whose type
tokens or `space.s` leave its two dock text lines no room to draw.
`dock.row.height` (default 52), `dock.caption.width` (default 136),
`dock.roster.row.height` (default 42), `dock.mark.size` (default 15) and
`color.session.1`..`color.session.8` are canonical tokens; the gaps use
`space.s`. The session hues are one owner-signed palette, canonical and
identical in every built-in theme (no theme overrides them): `#90E2E2`
`#39C4DF` `#9BDBFD` `#A2A8FC` `#D5C7FF` `#CB9AE8` `#EEBFED` `#E592C8`, cyan
to pink. They follow a rule, and values may be tuned only within it: each hue
is at least 30° of OKLCH hue from every theme's `color.caution`,
`color.error` and `color.success`; none equals a status, severity,
`color.on_surface.variant` or `color.primary` value; and each keeps 3:1 or
more on the dock pill (`color.surface.container.low` at `opacity.surface`)
over any desktop from black to white. Amber stays reserved for "needs you".
A config test enforces the rule.

`[displays."<key>"] zones = ["dock"]` moves the column to that display like
a zone (it stays on the primary when the key matches no monitor), but `dock`
is not a zone: `hud_surfaces` never lists `zone:dock`.

`[runtime]` also holds the launch settings the control panel edits:
`mcp_port` (default 9090) and `grpc_port` (50051), 0 disabling either and
the two different; `fps` (1-240, default 60); `log_level` for the log file
(`error`, `warn`, `info` default, `debug`, `trace`); and `debug_zones`
(zone outlines, default false). `answer_window_ms` is the live saved default
for action notifications (integer milliseconds, 1–300000 inclusive, default
60000); invalid values fail configuration validation. It has no flag or
variable override. `go_to_apps` is a startup-only array of eligible Windows
process executable names for Go to session. The default list is
`WindowsTerminal.exe`, `Code.exe`, `Code - Insiders.exe`, `Cursor.exe`,
`OpenConsole.exe`, `conhost.exe`, `wezterm-gui.exe`, `alacritty.exe` and
`mintty.exe`. A classic console window (`ConsoleWindowClass`) counts as
`conhost.exe`, whichever shell owns it. An explicit array replaces the
defaults and `[]` disables lookup. `question_placement` (live, saved from the Layout card
row "New questions appear on"; no flag or variable) chooses where a new
question card (a notification with a callback action) appears: `focused`
(default) is the monitor of the foreground window, or the pointer's monitor
when there is none, it is the HUD itself, or it is the shell desktop;
`pointer` is the monitor under the pointer; `fixed` is the notification
display (the primary unless `[displays]` moves `notification-area`). Any
other value fails configuration validation. The display is sampled once,
when the question is presented (at `delay_ms` when it comes due), with no
hook, timer or idle work; a monitor without an overlay means the
notification display. With `focused`, a display the foreground window chose
is covered when Windows reports a full-screen Direct3D app or presentation
mode and that window fills its monitor: the question goes to the pointer's
monitor if that differs, else the notification display if that differs,
else (Direct3D only) the first other overlaid display, primary first;
otherwise it stays. Each covered placement logs one info line
(`question placement: DISPLAY1 covered (presentation_mode); placed on
DISPLAY2`). Other cards, including url- and copy-only ones, use the
notification display. A placed card draws at the notification-area position
on its display's rect and scale, in that display's stack; it never moves,
a same-key replacement keeps its display, and if its display disconnects it
shows on the notification display until its assigned display reconnects. All
displays share one `Stack{max_depth:5}`
trim. A changed setting applies to the next question; no visible card moves.
For the launch settings, precedence, highest first: a command-line
flag (`--mcp-port`, `--grpc-port`, `--fps`, `--debug-zones`), an
environment variable (`TZE_HUD_MCP_PORT`, `TZE_HUD_GRPC_PORT`,
`TZE_HUD_FPS`, `TZE_HUD_DEBUG_ZONES=1`, `TZE_HUD_FILE_LOG`), `[runtime]`, the
default. Ports are read at start; the rest change live from the panel.

## Widget dock

With a `[dock]` table in the config ([Configuration](#configuration)), each
session can show its own widgets in a runtime-owned column: one row per
session, at most one instance of each accepted type per row, addressed as
`dock:<type>` for each type in `[dock] accepts`. Without the table there is
no dock and no `dock:` entry. `app/tze_hud_app/config/production.toml` enables
`[dock] accepts = ["progress-bar", "countdown"]`, replacing the owner-placed
`main-progress` and `main-countdown` singletons one-for-one while keeping
`main-gauge` and `main-status`. Because the dock is MCP-only, resident gRPC
clients have no production progress bar (or countdown) unless the owner
declares a widget instance in config.

- **Identity.** An instance is (agent, session, type). A session's first
  `hud_publish` to `dock:<type>` creates its instance; later publishes update
  it in place with widget semantics (typed `params`, partial updates,
  transitions, `clipped`). There is no caller key: a session that needs two of
  one type uses a card. Calls without `Mcp-Session-Id` are the agent's one
  unscoped session, with a row of their own and no caption. gRPC has no dock
  addressing, and no `widget:` name reaches a dock instance on either plane.
- **Permission.** The `widget:*` class (or `*`) grants every `dock:<type>`; a
  single-widget grant does not. Without it discovery lists no `dock:` entry
  and calls return `NOT_ALLOWED` naming `widget:*`.
- **Discover.** One entry per accepted type, in `accepts` order, with the
  bundle's model parameters rendered as on a widget entry. The caller
  session's live instance adds `held:true` and `expires_in_ms`. Other
  sessions' instances are invisible and never make an entry `busy`.
- **Publish.** Only `params` and `ttl_ms` apply. `key`, `display_name`,
  `content`, `status`, `expects_reply`, `wait_ms` and a positive `delay_ms`
  return `INVALID_ARGUMENT` ([Errors](../api.md#errors)); dock publishes are immediate.
- **Lifetime.** Each publish expires its instance `[dock] auto_clear_ms`
  later (default 15 min), with the widget "Clears after" rule: a shorter
  `ttl_ms` wins, and `ttl_ms` 0 or longer is capped. The limit is read at each
  publish, so a changed setting applies from an instance's next publish. A
  republish that omits a countdown's `ends_in_ms` keeps its deadline, so a
  longer countdown is kept by republishing within the limit. `hud_hold` works
  as on a widget inside that limit: `ttl_ms` 0 keeps the time left to publish
  + limit, a shorter `ttl_ms` re-times to now + `ttl_ms`; with no live
  instance it returns `NOT_HELD`. `hud_clear {"surface":"dock:<type>"}`
  releases only the caller session's instance; with none it succeeds.
  `DELETE /mcp` and the 64-session eviction release a session's instances at
  once; a crashed client's expire on the limit. The Agents card's Clear and
  Unpair remove them in every session. Safe mode pauses their TTL and refuses
  publish and hold with `SAFE_MODE_ACTIVE`. Hiding the widgets class, or Hide
  all, hides the whole dock including captions; publishes keep landing
  (invariant 10).
- **Layout.** Runtime-owned. Rows keep the order in which each session's
  first live instance appeared, so a new session's row appends at the bottom.
  A row is `dock.row.height` tall: a `dock.caption.width` caption pill
  (`color.surface.container.low` at `opacity.surface` with `color.outline.variant`
  hairline) holding the session label (including any ` (2)` suffix) at 1.5× the
  size and line height of `type.label.m` in `color.on_surface.variant`,
  ellipsized and vertically centred (blank for an unscoped or unlabeled
  session), then its instances in arrival order, each
  scaled to the row height with its aspect kept. Items and rows are `space.s`
  apart. A row leaves with its last instance. When a row or instance leaves,
  what follows moves up or left once over `motion.exit.ms` with
  `motion.exit.easing` (a snap with Windows animations off); while the pointer
  is inside the column the move waits and the vacated slot stays reserved, so
  nothing moves under the pointer. A new row that would land past the
  column's end closes those slots at once, unless the pointer is inside. The
  column starts at x 5%, y 12% of its display, spans 73% of its height, and
  is as wide as the widest possible row (caption plus one of each accepted
  type). If that exceeds 35% of the display width the whole dock scales down
  uniformly (`/admin/status` `dock.scale`). Sizes follow the display scale ×
  the zoom (Windows text size × `ui.scale`). Each instance has its own
  runtime hover, as a placed widget does. On the primary display, hovering the
  visible dock reveals a single whole-dock move handle above the painted rows
  (no per-row handles; row bodies stay click-through). Dragging it moves the
  whole dock for this runtime session, and right-clicking the handle offers
  "Reset to default" (clear, expiry and republishing keep the session
  placement; switching monitors or restarting restores the default aperture).
  An empty dock draws nothing.
- **Capacity.** As many rows as fit the column's height, at most `max_rows`.
  A publish that needs a new row when none is free (including slots held
  vacant while the pointer is inside the column) fails `CONTENT_REJECTED`
  with `dock full; show this in a card` and changes nothing; a new instance in
  an existing row and updates always land. No instance is evicted to admit
  another session's. If a display or scale change later leaves too little
  room, the bottom rows stop drawing and `/admin/status` `dock.overflow` lists
  them until room returns (invariant 6). With no display for the dock, new
  rows are refused and live ones are kept undrawn.
- **Progress bar.** `dock:progress-bar` draws the bundle's 320×52 dp dock
  presentation (matching `dock.row.height`) with the same params, track,
  severity marks and 180 ms hover tooltip as the standalone 320×50 dp widget:
  the label uses `type.title.m` (16 dp) in `color.on_surface`, the percent
  readout uses `type.readout` at `type.gauge.readout.size` (18 dp, matching
  the 18 dp session caption beside it), and clipped-label hover text wraps in
  `type.body.m` (14 dp).
- **Countdown.** `dock:countdown` draws the bundle's compact 160×52 dp dock
  presentation with the same params, deadline and tick schedule as the
  standalone 360×76 dp countdown card. The label
  (`type.body.m`) is on the first line and the readout (`type.readout`) on the
  second, both `color.on_surface` and inset by `space.s`; warning adds a
  `color.caution` triangle and error a `color.error` diamond at the end of the
  readout line. A long label ends in an ellipsis on a grapheme boundary and
  `clipped` reports it; the readout is never cut. Hovering a clipped label for
  180 ms shows the full label in a surface-token tooltip beside the column
  (outside when it fits, else inside, kept in the work area); it closes when
  the pointer leaves, the label fits, or the dock is hidden. Any bundle may
  ship such an alternate as `[[dock.layers]]` in its `widget.toml`, sharing
  its schema; the row-shape rule then measures it.
- **Session roster.** `[dock] roster` accepts `"collapsed"` (default),
  `"expanded"` or `"off"` (`"off"` keeps the widget-only dock above), and
  Control Panel → Layout exposes **Dock session rows** (`Collapsed` / `Expanded` /
  `Off`, live and saved to `[dock] roster`, Reset restores `Collapsed`). Every
  live scoped MCP session that is not a linked sibling
  (`_meta["tze.hud/parent"]`) gets exactly one row: its widget row while it
  holds a dock instance, else a compact `dock.roster.row.height` (default
  42 dp) caption-only row in a roster section below the widget rows, ordered by
  scope start. Short-lived non-session scopes such as background `ask` and
  per-PR cards get their own row while live; a linked sibling has no row and
  folds its unanswered questions onto its parent's row. Unscoped calls never
  get a caption-only row, and an unscoped widget row keeps no caption, mark or
  `×`. Publishing a dock widget moves a caption-only row to the bottom of the
  widget section; clearing or expiring its last widget while the scope lives
  (including after an adapter crash) returns it to its arrival slot in the
  roster section.
  - **Collapse.** In `"collapsed"` mode, caption-only rows fold into one
    hoverable pill summary (`"▸ <N> sessions"` plus `" · <M> unread"` when any
    folded row has unread portal output); widget rows never fold. The roster section
    expands in the same frame whenever a folded caption-only row turns amber
    (`waiting` or reported `blocked`; a widget row turning amber never expands
    it) or when the owner presses the summary line, and collapses 3 s after the
    last folded amber state clears and the pointer is outside the dock column
    (one scheduled wake; a new folded wait or block within the 3 s cancels
    collapse).
  - **Marks, swatches and tooltips.** Each scoped row reserves a
    `dock.mark.size` (default 15 dp) slot inside `dock.caption.width`:
    - `waiting` (derived by the runtime): filled `color.caution` dot when the
      scope or its linked sibling holds an unanswered callback or reply-field
      card (reusing the notification stack's unanswered-question predicate;
      URL-only cards and attached portals never count).
    - `blocked` (reported via `notifications/tze/session_state` with reason
      `question | permission | input`): hollow `color.caution` ring; amber
      means "needs you" (covering `waiting` and `blocked` only).
    - `working` (reported): static hollow `color.on_surface.variant` ring.
    - `done` (reported): calm `color.on_surface.variant` check (`✓`, never
      caution-coloured), clearing 10 minutes after its `since` timestamp or on
      the next state change through one scheduled wake.
    - Precedence: `waiting` overrides any reported state in the mark slot;
      storing the same active state again schedules no frame, and a scope
      ending clears its mark until a re-initialized session reports state
      again.
    - Unread portal output draws the caption in `color.on_surface` instead of
      `color.on_surface.variant`. With `[dock] session_hue = true` (default
      `false`), each captioned row also draws a 3 dp swatch in `color.session.N`
      (`N` = lowest free slot `1..8`, stable while the scope lives and reused
      after it ends). Hovering a caption shows a tooltip with the full label,
      active marks and unread count in words (e.g.
      `waiting · blocked: permission 4 min · 3 unread`), and `last call <age>`
      computed at hover.
  - **Row controls (`Reply`/`Send` and `×`).** Hovering any scoped row keeps its
    session label visible and reveals a trailing `Reply`/`Send` chip (when a
    live reply turn is available) beside a 30 dp scaled `×` (not on unscoped
    rows). The dock reply editor submits on Enter, renders a real caret and
    selection highlight, and clears selection then closes on Esc while
    preserving the draft for the live turn. Pressing and releasing on `×`
    (release-on-origin, works even when the adapter is hung or safe mode is
    active) ends that session's scope and any linked sibling through `.4`'s
    scope-release function with no agent round trip: cards, dock instances,
    widget publications and delayed publishes leave, portals are reclaimed,
    armed waits return `"gone": "cleared"`, un-ACKed input is discarded, no
    lease is revoked, and the ended `Mcp-Session-Id` returns HTTP 404 so the
    adapter re-initializes transparently on its next call (appending a new row
    at the end and reporting `reattached: true` on its next portal publish).
  - **Capacity and hiding.** Caption-only rows never count toward `max_rows` or
    dock-full refusals (invariant 7). When an expanded roster section exceeds
    the height left below the widget rows, the first fitting rows draw by
    arrival and the last fitting slot reads `+<N> sessions · <k> waiting`;
    nothing is removed (invariant 6). Hiding the widgets class or Hide all
    hides all rows, marks, `×` and summaries while marks keep updating
    underneath (invariant 10). No model-visible tool, parameter, reply field or
    token budget changes.

## Widget bindings

The compact model schema retains `gauge.label` (metric name),
`progress-bar.label` (32-byte task text), status `label`/`reason`, values and
severity/status enums. Styling and hover state no longer spend discovery tokens:

- `status-indicator.theme` (`minimal|system|friendly`) is an owner choice in
  `initial_params`, independent of `[design_tokens].theme`.
- Gauge/progress-bar `fill_color` is an owner info-color override. Severity
  warning/error always use their theme tokens.
- `tooltip_visible` stays in the bundle schema for runtime hover (180 ms by default),
  with its declared SVG bindings. Agents neither discover nor publish it.

The gauge card takes its logical geometry from `gauge.*` tokens and its centered
percentage size from `type.gauge.readout.size`. Keep `gauge.ring.circumference`
consistent with `2π × gauge.ring.radius` when overriding the ring. SVG units map
once into the configured widget box. The Layout card reads that same instance
geometry: the production 128×132 logical ring replaces the bar box without a
second DPI multiplier. `state.hidden.opacity` and `state.visible.opacity` control
bound layer visibility.

Numeric bundle binding outputs (`attr_min`/`attr_max`), hover `delay_ms` and
hover trigger rectangle components (`x_pct`, `y_pct`, `width_pct`, `height_pct`) accept
numeric token placeholders as well as numbers. They resolve after TOML parsing;
invalid/non-finite numeric tokens reject the bundle. Hover delay must be an
integer in the u32 range. The gauge defaults to 180 ms; agents continue to use
only the existing model parameters.
Hover rectangles retain the normalized bounds check after token resolution.

## Widget bundles v2

`widget.toml` manifests enforce strict schema validation (unknown fields and
unsupported sections fail with `WIDGET_BUNDLE_INVALID_MANIFEST`), bounded file
reads (`widget.toml <= 64 KiB`, SVG `<= 256 KiB`, `<= 16` layers, `<= 32`
params, rejecting `..` segments and escaping symlinks), and backwards-compatible
v2 extensions:

- **Bounded collection parameters:** `type = "f32_series"` (`series_max_len`
  `1..=64`, optional `f32_min`/`f32_max`) and `type = "items"` (`items_max_len`
  `1..=16`, flat `{ label, value?, state? }` entries with optional
  `item_label_max_bytes` `1..=64`, `item_value_min`/`item_value_max`, and
  `item_allowed_states`). Both are supported in `initial_params`, MCP
  `hud_publish`, gRPC `Publish`, and restart handoff; invalid, non-finite, or
  out-of-range inputs fail closed with `WIDGET_PARAMETER_INVALID` without
  clamping.
- **GPU-native layers (`[[gpu_layers]]` / `[[dock.gpu_layers]]`):** `sparkline`,
  `arc`, `bar_group` (`horizontal | vertical | segmented`), `grid`, and `text`.
  GPU-only bundles (`layers = []`) require `view_box = [w, h]`; hybrid bundles
  that specify `view_box` must match their SVG `viewBox`. Updating params that
  only affect `[[gpu_layers]]` skips SVG substitution and `resvg` rasterization.
  Rendered `text`/`bar_group`/`grid` labels ellipsize on grapheme boundaries and
  populate `clipped` in `hud_publish`.
- **Multi-stop thresholds & closed formatters:** `mapping = "threshold"`
  supports `stops = [{ at, value }, ...]` (`1..=8` ascending stops) + `below`
  for numeric, color, or `text-content` targets, and `[[gpu_layers]]` supports
  `color_stops`. Safe numeric formatting (`scale`, `offset`, `series_reduce`,
  `format = "raw|int|fixed1|fixed2|percent|compact_si"`, `prefix`, `suffix`,
  `suffix_param`, `empty_text`) works on both SVG bindings and GPU `text`.
- **User bundles & visual hot-reload:** `<config_dir>/widgets/` is scanned
  automatically when present (silent when absent), ordered between
  `[widget_bundles].paths` and built-ins (`sparkline`, `segmented-bar`,
  `status-grid` ship embedded as opt-in GPU-only bundles, disabled in default
  `production.toml`). Visual-only edits under `<config_dir>/widgets/` hot-reload
  without restarting while preserving active publications; schema, origin, or
  type-list changes are refused (keeping the last-good bundle) and reported in
  `/admin/status` under `"widget_reload"`.
