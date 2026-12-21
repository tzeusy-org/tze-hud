# Design tokens and themes

[API overview](../api.md)

Agents never send styling. Every color, size, radius, font, and timing
the runtime draws with is a design token in the config file, resolved
once at startup and applied through `RenderingPolicy`, widget
`{{token.key}}` placeholders, and the compositor token map. The
canonical keys, their descriptions, and their defaults are in
`CANONICAL_TOKENS` (`crates/tze_hud_config/src/tokens.rs`).

**Sizes are logical (dp).** Every size token (font sizes, spacing,
radii, strokes, portal and panel chrome, in canonical and
`portal.*` keys alike) is drawn at the monitor's Windows scale factor × the Windows text size × `ui.scale` physical pixels (text size × `ui.scale` is held within 0.5–3.0): at 150% a 16 dp body is 24 px, and
`"ui.scale" = "1.25"` (or Windows text size 125%) makes it 30 px. `ui.scale` is a `[design_tokens]`
value (quoted, like every token) from 0.5 to 3.0, default 1; a value
outside that range fails config validation with `TokenValueParseError`,
and a theme that sets it is invalid, because it is the owner's preference
rather than part of a look. A zone placed on a secondary monitor is drawn
and hit-tested at that monitor's scale; portals, tiles and the panel use
the primary's. A DPI change or a new monitor restyles zones, portals and
the panel on the next frame. Hairlines (the transcript
divider) round to whole pixels, at least one. Opacity, weights, ratios
and timing do not scale. Zone boxes are fractions of the display and
keep their size. A widget box is drawn at the Windows text size × `ui.scale` times its configured
size, grown about its centre and kept on the display (an edge-anchored
widget keeps its edge); its SVG is rasterized at that size. The layout
(the Layout card and `geometry`) stays at 100%. A monitor's own scale
does not resize widgets, since their boxes already follow the display. The runtime
records the result as `runtime.px_scale` (and `runtime.px_scale@<zone>`
for a zone on a secondary), which config may not set.

The portal transcript renders bold, italic, inline code and indented
`>` quotations. Label a fenced code block with Python, Rust, JavaScript,
TypeScript, Go, SQL, shell, JSON, YAML or TOML for local syntax highlighting.
The first word of the label selects a lightweight lexer. Unknown or missing
labels keep ordinary code styling. Colors use `color.primary` for keywords,
`color.success` for strings, `color.caution` for literals,
`color.on_surface.variant` for comments and `color.on_primary.container`
for function names. Missing roles inherit the code foreground. The parser
limits highlighting on dense input without shortening the code copy range.
Embedded languages and nested comments may be colored inaccurately.

Widget bundles resolve placeholders at load in their SVG layers and in
`widget.toml`: discrete `value_map` values (e.g. a status color), string color
defaults (`default = "{{token.color.primary}}"`; a literal `#RRGGBB[AA]` also
works), numeric binding outputs, hover delay and normalized trigger rectangles. The built-in gauge, progress-bar and
status-indicator draw tonal cards from the semantic roles
(`color.surface.container[.low|.high]`, `color.outline.variant`, `color.primary`,
status roles) and the `type.*` scale. The gauge is a 128x132 card
(`color.surface.container`, `shape.l`) holding an 80x80 ring: a
severity-colored arc (hidden at `level = 0`) on a `color.on_surface.variant` track, clockwise from
12 o'clock, with `level` as a whole percent centred in `type.readout` at
`type.gauge.readout.size`, and clipped `label` below in `type.label.m`; hover
keeps `label` above the clipped `readout`. All three bundles' SVG viewBox
units are logical px; instance geometry sets the scale, and `production.toml`
sizes them at 1.5x the viewBox on a 3840x2160 panel.

Progress uses a 320×50 `color.surface.container.high` card with a `type.body.m`
label, non-color warning/error marks, and always-visible monospaced `type.readout`
percentage above a 4dp `color.on_surface.variant`-bordered track. Overflowing
labels ellipsize inside `progress.label.width` and reveal in a wrapped hover
banner. Status uses a 40dp `color.surface.container.low` pill in its 320×124
tooltip canvas: owner-selected marker, clipped status name, conditional
separator (hidden when `reason` is empty), and ellipsized inline reason.
`status.pill.radius` is half the pill's inner height (19.5dp by default), applied
to both SVG radii. An owner changing pill/canvas dimensions must also keep
`status.hover.height_pct` equal to pill height divided by canvas height so the
hover target follows the visible pill.
Online uses `color.success`, away/busy use `color.caution`, and offline uses
`color.on_surface.variant`. The minimal marker also tells away from busy by
shape: busy masks a bar out of the dot (1.2 × 0.4 `status.marker.radius`),
so the pill shows through it. Hover retains the clipped owner label and wrapped
reason tooltip; all geometry, paint, type and hover dwell come from tokens.
Model parameters and their limits are unchanged.

**A theme is a named set of token values, with no layout logic.** The
built-in themes are `assets/themes/<name>.toml`, compiled into the exe:
`tonal-glass` (the default), `blueprint` (after Palantir's open-source
Blueprint dark theme: neutral grays, 4 px corners, Segoe UI), and `classic`
(the look before the redesign: black/navy surfaces, white text and a blue
interaction accent). Classic declares the complete semantic palette while
retaining its legacy notification values. Shared spacing, type and easing
literals are explicit theme choices; they do not indicate missing roles.
Config picks one with the reserved key `theme`:

```toml
[design_tokens]
theme = "tonal-glass"              # unset means tonal-glass
"shape.m" = "12"                   # any other key overrides one token
```

Tokens resolve in three layers, each winning over the one before:
canonical defaults, then the selected theme, then the other
`[design_tokens]` entries. `tze_hud_config::themes::resolve_config_tokens`
does this as a pure function. An unknown theme name fails config validation
with `UnknownTheme`, and the error lists the available themes.

**OS motion layer.** On Windows the runtime reads "Show animations"
(`SPI_GETCLIENTAREAANIMATION`) at startup and on each config reload; there is
no live OS watch. When it is off, a layer between the theme and the config
entries sets exactly five durations to `0`: `motion.enter.ms`,
`motion.exit.ms`, `motion.state.ms`, `portal.transition.in_ms` and
`portal.transition.out_ms`. An explicit `[design_tokens]` value for one of
them still wins. The runtime records the state as the reserved key
`runtime.reduce_motion` (`[design_tokens]` rejects it), and while it is set
widget publishes on both planes snap their transition to 0. The control
panel's Advanced tokens rows show "Windows animations off" as the source of
the zeroed motion values. No model-visible payload changes. Off Windows, and when the setting cannot be read, animations stay on.

**Windows preferences.** With "Show animations", the runtime reads the
Windows text size (Settings › Accessibility › Text size, HKCU
`Software\Microsoft\Accessibility` `TextScaleFactor`, 100–225%), the caret
blink time (`GetCaretBlinkTime`), and the caret blink timeout
(`SPI_GETCARETTIMEOUT`) at startup and on each config reload,
including a reload whose `[design_tokens]` are unchanged; there is no live OS
watch. The text size scales the whole HUD as a factor under `ui.scale` (see
sizes above), so at 225% the HUD cannot go below 112.5%. The blink time is
the composer caret's half-period, clamped to 200–1200 ms; with Windows caret
blinking off the caret is steady and schedules no frame. The blink timeout
(clamped to 1,000–600,000 ms, or `0` for infinite) stops blinking after idle
silence so a quiet focused portal settles solid-visible and schedules zero
frames until new input. They are recorded as the reserved keys
`runtime.text_scale`, `runtime.caret_blink_ms` (`0` = steady), and
`runtime.caret_timeout_ms` (`0` = never time out), which `[design_tokens]`
rejects; unlike the motion layer, nothing in the config overrides them. Off
Windows, or when unreadable, the text size is 100%, blink is 530 ms, and
timeout is 5,000 ms, and the token map is exactly as without them.
`/admin/status` `os_prefs` reports all three. No model-visible payload changes.

**Live changes.** Editing `[design_tokens]` in the running HUD's config file
(or using the control panel's Appearance and Advanced tokens cards) restyles
it without a restart: zones, widgets (their SVGs re-resolve), portals and
the panel take the new tokens on the next frame. The HUD watches the
config's folder (no polling) and applies an edit 250 ms after the last
write (at most 2 s after the first). A file whose table is unchanged since
the HUD last read or saved it only re-reads the Windows preferences, so a
panel change that could not be saved survives an unrelated edit. A
table that startup would refuse (an unknown theme, a reserved or malformed
key) or a file that is not valid TOML keeps the current tokens and is
reported in `/admin/status` `config_reload`. Still read once at startup: the MCP widget
transition time (`motion.state.ms`), so changing it takes a restart. The
Windows animation preference is re-read on each reload: once it is off, MCP
widget publishes snap to 0 from that reload on; if the HUD started with it
off, MCP transitions stay 0 until a restart after it is turned back on. Widget text follows the live `font.*` roles like
zone text. Other config sections apply after a
restart (or live from the control panel). Keep config
overrides for values specific to one deployment. The visual design
belongs in a theme.

Each built-in theme's `state.hover.opacity` is a value at which one
`color.on_surface` hover layer keeps every text role at 4.5:1 or more, in
linear light (the renderer's blend space), on every opaque surface it hovers:
the intended highest card and the control panel's cards, panel and caution
tiles. Tonal Glass uses `0.034` and Classic `0.025`, each the highest such
value (limits: `color.on_surface.variant` on
`color.surface.container.highest`, and `color.primary` on
`color.surface.container`). Blueprint uses `0.04` with gray5 `#C5CBD3` as
`color.on_surface.variant`: hovered muted text on
`color.surface.container.highest` holds 4.84:1 and the hover step is a
visible 1.36:1 (its limit is about `0.05`). The control panel and the
dock's Reply and close chips draw the token as is, with no floor or boost.
The panel keeps exactly one hover layer under any
pixel: a hovered part (Reset, a Choice arrow, a stepper button) tints itself
and its row keeps only its focus ring. Colours the renderer picks for a
card control's own surface (accent, destructive and error labels, and a
focus ring set to no offset) must hold their minimum both at rest and under
that control's hover layer. Filled primary actions (`color.on_primary.container`
on `color.primary.container`) hold 4.5:1 at rest and hovered in every
theme. Blueprint's `color.primary` is its
dark-theme text shade, blue5 `#8ABBFF`, at 4.5:1 or more on every container
tier at rest.

Text holds 4.5:1 over any desktop, black to white, at rest and under the
hover layer wherever one applies, in every built-in theme on these
surfaces: notification, alert and system cards, and the dock chip, dock
tooltip and status bar, drawn at `opacity.surface`.
Tonal Glass and Blueprint draw their cards opaque (`opacity.notification`,
`opacity.alert` and `opacity.system_card` at 1.00), as does Tonal Glass
`opacity.surface`, and Classic its notification card. Classic's alert
banner (0.90) and system card (0.96) and Classic and Blueprint
`opacity.surface` (0.96) pass while translucent. Contrast is computed in
linear light, the renderer's blend space. This does not
certify subtitles, portal colours, pressed layers, fades or explicit config
overrides; consumers must validate their actual composition.

Theme files accept canonical keys and the 42 existing portal color keys
documented in `crates/tze_hud_config/src/portal_tokens.rs`, including
`portal.frame.background`, `portal.transcript.background`, and
`portal.composer.background`. These colors use `#RRGGBB` or `#RRGGBBAA`
string values. Unknown keys, noncanonical portal number/font/timestamp keys
(other than `portal.transcript.max_measure_px`, below), malformed colors, and
nonstring values remain errors. Accepting these existing
color overrides adds no canonical defaults and leaves built-in palettes and
explicit config precedence unchanged.

All three built-in themes also supply portal colors from their own semantic
roles: frame and transcript use `color.surface.container`, composer uses
`color.surface.container.highest`, code uses the high container, and dimmed
content uses the low container. Text uses the corresponding on-surface roles;
status cues keep the theme's primary, success, caution and error meanings.
Composer selection and `portal.transcript.selection_color` (OUTPUT selection,
defaulting to the composer selection color) keep the portal default, since no
theme role is a selection highlight. These color mappings do not change
portal sizes, fonts, numeric defaults or behavior. Explicit `[design_tokens]`
color overrides still take precedence.

Each built-in theme also sets `portal.transcript.max_measure_px = "720"`, the
one numeric portal key a theme may set (a non-negative dp value). Transcript
prose wraps at 720 dp on a wider pane; fenced and indented code blocks and
their backgrounds keep the full pane width. The canonical default stays `0`
(unbounded), and an explicit `[design_tokens]` value still wins.

**Semantic families** (Tonal Glass values; sizes are dp):

| Family | Keys |
|---|---|
| Surfaces | `color.surface`, `color.surface.container`, `color.surface.container.{low,high,highest}`, `opacity.surface`, `opacity.scrim` |
| Roles | `color.on_surface[.variant]`, `color.outline[.variant]`, `color.primary`, `color.on_primary`, `color.[on_]primary.container`, `color.success`, `color.caution`, `color.error`, `color.[on_]caution.container`, `color.[on_]error.container` |
| State | `state.hover.opacity`, `state.pressed.opacity`, `focus.ring.width`, `focus.ring.offset` |
| Notification card | `color.notification.container[.low]`, `color.notification[.caution\|.error].outline`, `color.on_notification.{variant,caution,error}`, `opacity.notification`, `shape.notification`, `space.notification`, `type.notification.{title,body}.{size,line_height,weight}` |
| Alert banner | `color.alert.container`, `color.alert.{caution,error}.container`, `color.alert.outline`, `color.on_alert[.variant\|.error]`, `color.severity.{info,warning,critical}` (the severity mark), `opacity.alert`, `shape.alert`, `space.alert.{margin,horizontal,vertical}`, `type.alert.{title,body}.{size,line_height,weight}` |
| Safe mode | `safe_mode.overlay.color` (the full-display dim), `safe_mode.banner.color` and `safe_mode.banner.height_px` (the top bar, dp). They style the safe-mode overlay drawn on the control panel's display when panel chrome is omitted (such as `/admin/screenshot`) and do not dim non-panel displays. A theme may set them; `[design_tokens]` cannot. Every built-in theme keeps the canonical dim and amber bar |
| Gauge ring | `gauge.{width,height,edge.*,ring.*,caption.y,hover.delay_ms}`, `type.gauge.readout.size` (centred percent; family and weight follow `type.readout`) |
| Progress card | `progress.{width,height,edge.*,content.x,text.y,label.width,track.*,readout.*,hover.delay_ms}`, `type.label.m`, `type.readout.family` |
| Status pill | `status.{width,height,pill.*,edge.*,marker.*,name.x,text.*,separator.*,reason.*,tooltip.*,hover.*}`, `type.body.m`, `type.label.m` |
| Choice actions | `notification.action.link_mark`, `link.feedback.ms` (how long "Opened" or "Couldn't open" shows; default 1500), `notification.action.hold.ms` (destructive hold, integer ms 0–3000, default 600; 0 = no hold), `notification.press_guard.ms` (fresh-card press guard, integer ms 0–3000, default 400; 0 = off; not zeroed when Windows animations are off) |
| Motion | `motion.{enter,exit,state}.ms`, `motion.{enter,exit}.easing` (`linear`, `standard`, `decelerate`, `accelerate`) |
| Shape | `shape.{xs,s,m,l,xl,full}` (corner radius) |
| Spacing | `space.{xs,s,m,l,xl,xxl}` (4 px grid) |
| Type | `font.sans`, `font.mono`, and `type.<role>.{family,size,line_height,weight}` for the roles `code.display`, `caption.display`, `headline.s`, `title.m`, `body.m`, `label.m`, `label.s`, `readout` |

Font family values are free-form family names. A name that is not loaded
falls back to the renderer's default face for its role (see
[Fonts](#fonts) for how names resolve). The retired pre-theme zone keys
(`color.text.{primary,accent}`, `color.border.default`,
`opacity.backdrop.default`, `typography.body.*`, `spacing.*`,
`border.radius.{small,large}`) are removed; zone elements read the semantic
roles directly.

**Notification cards** (`notification-area`) read their own card roles,
so a theme can style cards without restyling every surface that shares
the generic roles. A card is `color.notification.container` (urgency 1)
or `color.notification.container.low` (urgency 0) at
`opacity.notification`, with a `stroke.border.width`
`color.notification.outline` hairline, `shape.notification` corners and
`space.notification` padding; cards stack `space.s` apart. The title uses
`type.notification.title.*` in `color.on_surface`, the body
`type.notification.body.*` in `color.on_notification.variant`. Urgency 2
fills with `color.caution.container` under
`color.notification.caution.outline`, with `color.on_notification.caution`
text; urgency 3 fills with `color.error.container` under
`color.notification.error.outline`, with `color.on_notification.error`
text. Tonal Glass and Blueprint set these roles to their generic surface,
outline, text, corner, padding and type values; Classic sets its legacy
card look (opaque black and navy fills, a grey hairline, white text,
14 dp corners, 9 dp padding, a 15/700 title and a 13.5/400 body). The
dismiss × fills a square as tall as the title line, `space.s` from the
text. Actions are `space.xxl` tall with `space.m` label padding,
`shape.s` corners and `type.body.m` labels at `type.label.m` weight: the
first is filled `color.primary.container` with
`color.on_primary.container` text; the others are transparent with
`color.primary` text on a neutral card or the tone's text role on caution
and error cards. Hover and press add `state.hover.opacity` /
`state.pressed.opacity` layers of `color.on_surface`; keyboard focus draws
a `focus.ring.width` ring in `color.primary`. The zone's explicit margins,
radius, title size and weight and backdrop opacity keep precedence; an
explicit title size scales the whole card type ramp.
`color.notification.urgency.*`, `opacity.notification.backdrop`,
`typography.notification.dismiss.font_size_px` and
`typography.notification.dismiss.font_weight` are retired: themes do not
set them and a `[design_tokens]` entry for them is ignored.

**Alert banners** (`alert-banner`) are the same card drawn from their own
roles. A banner is inset `space.alert.margin` from the zone's sides and
top, and banners stack that far apart (severity first, then newest); the
zone grows to its last banner. Urgency 0-1 fill with
`color.alert.container`, urgency 2 with `color.alert.caution.container`
and urgency 3 with `color.alert.error.container`, at `opacity.alert`,
under a `stroke.border.width` `color.alert.outline` hairline, with
`shape.alert` corners and `space.alert.horizontal` /
`space.alert.vertical` padding. The title uses `type.alert.title.*` in
`color.on_alert`, the body under it `type.alert.body.*` in
`color.on_alert.variant`; a banner without a title shows its message in
the title role. Urgency 3 text is `color.on_alert.error`. Severity shows as a `space.xs` left accent bar and a mark in the icon column:
a `space.xl` ring (`focus.ring.width` stroke) with an `i` (urgency 0-1) or `!`
(2-3) in the title role, tinted `color.severity.info`, `.warning` or
`.critical`; a transparent tint draws neither accent bar nor mark and the text
keeps the full width, and an agent icon replaces the mark while keeping the
accent bar. The dismiss ×, actions and states are the card's. Tonal Glass and
Blueprint set severity-tinted inset banners (primary/info, caution and error
containers) with bold 18 dp titles, >= 4.5:1 contrast text roles, and primary,
caution and error accents; Classic sets its legacy banner (a flush, square strip
filled #4A9EFF, #FFB800 or #FF0000 at 0.90, black text, no hairline or mark,
8 dp side padding, a 24/700 title over a 21.6/400 body). The alert
banner's older keys are retired and ignored like the card's:
`color.on_severity.*`, `color.severity.error`, `color.backdrop.default`,
`opacity.backdrop.opaque`, `typography.heading.{family,size,weight}`,
`typography.notification.{body.scale,title.weight}`,
`notification.action.{height,gap,padding}_px`,
`notification.action.background{,_hover,_pressed}` and
`typography.notification.action.{font_size_px,font_weight}`.

**Adding a theme:** add `assets/themes/<name>.toml` as a flat map of
quoted canonical keys to string values, then add it to `BUILTIN_THEMES`
in `crates/tze_hud_config/src/themes.rs`. Keys a theme leaves out keep
their canonical defaults. A unit test checks that every built-in theme
uses only canonical keys and that each value parses as its token's kind
(color, number, family name, or easing).

## Fonts

Fonts are runtime config, never an agent payload. Text uses one of three
roles, `sans`, `mono`, or `serif` (the `FontFamily` keywords `sans-serif` /
`system-ui`, `monospace`, `serif`). Each role's family is set by a free-form
design token:

```toml
[design_tokens]
"font.sans" = "Inter"         # default "IBM Plex Sans"
"font.mono" = "Cascadia Code" # default "IBM Plex Mono"
"font.serif" = "Georgia"      # default "DejaVu Serif"
```

A family name resolves to the first match, compared case-insensitively:

1. **Bundled:** `IBM Plex Sans` (400, 400 italic, 500, 600, 700), `IBM Plex
   Mono` (400, 500), `DejaVu Sans`, `DejaVu Sans Mono`, `DejaVu Serif`
   (400, 700).
2. **Fonts dir:** every `*.ttf|otf|ttc|otc` file directly in a `fonts`
   directory beside the config file is loaded at startup, if that directory
   exists. The location is fixed by convention, not configurable: a path is
   not a design value. (The runtime passes it to the compositor under the
   internal key `runtime.fonts_dir`, which `[design_tokens]` rejects with
   `CONFIG_INVALID_TOKEN_KEY`.)
3. **Windows system font, by name:** the HKLM/HKCU `...\Windows
   NT\CurrentVersion\Fonts` registry entries matching the name are loaded,
   and only those. The runtime never scans system font directories, so
   startup stays fast and the result stays deterministic. Off Windows this
   step does nothing.

A name that resolves nowhere logs one warning with the requested name and
the family used instead, and the role keeps its default. Code points a
family lacks (symbols, box drawing, Arabic, and so on) fall back per glyph
to the bundled DejaVu faces.

**System fallback for emoji, CJK and other scripts.** Text no loaded face
covers first draws as tofu and asks for Windows' own fallback faces: the
per-script families cosmic-text uses on Windows (for example Malgun Gothic
for Hangul) plus Segoe UI Emoji and Segoe UI Symbol. Han picks its face from
the user locale (`LANG`, else `GetUserDefaultLocaleName`): Yu Gothic for
Japanese, Malgun Gothic for Korean, Microsoft JhengHei UI for zh-TW,
MingLiU_HKSCS for zh-HK, Microsoft YaHei UI otherwise. The faces load on a background thread,
found through the same registry lookup as step 3, never on a frame; when
they land, text re-lays out once and the HUD repaints, with no republish.
A Hangul or kana miss also asks for the locale's Han face, since Malgun
Gothic and Yu Gothic cover Han too and would otherwise claim later Han text.
Each family is asked for once per run, so an absent one costs one lookup.
Loaded faces survive font and theme changes. Startup and text the loaded
faces cover load nothing extra. Off Windows the lookup finds nothing, so CI
keeps today's tofu. With no font tokens set, only bundled fonts load,
which is what CI and the tests use. Widget SVG text uses the same fonts and
roles as zone text (bundled faces plus the fonts-dir and system files the
roles loaded). A code point its family lacks falls back per glyph to the
first loaded face that has it, preferring a face of the same spacing:
monospaced text normally gets DejaVu Sans Mono, other text DejaVu Sans.

Programmatic entry point: `Compositor::set_font_config(FontConfig { sans,
mono, serif, fonts_dir })`. `set_token_map` calls it with
`FontConfig::from_token_map`, and it does nothing when the config is
unchanged.
