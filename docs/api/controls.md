# Human chords and the control panel

[API overview](../api.md)

Five global chords work while the overlay is unfocused and click-through
(Windows; each is set in `[runtime]` as modifiers Ctrl/Shift/Alt/Win plus
F1-F24, a letter or a digit, and all five must differ; one exception keeps
older configs loading: when `hide_hotkey` is unset and another key already
uses Ctrl+Shift+F8, that key keeps it and the hide chord is left unbound,
logged as a warning and reported in `hide_hotkey` as `registered: false`
with an `error` naming both keys; set `hide_hotkey` to bind one):

| Chord (default) | Key | Effect |
|---|---|---|
| Ctrl+Shift+F12 | `safe_mode_hotkey` | Pause agents and open the control panel; pressed again, resume and close |
| Ctrl+Shift+F11 | `panel_hotkey` | Open or close the control panel with agents running |
| Ctrl+Shift+F10 | `pairing_hotkey` | Open the control panel at Connect an agent, agents running |
| Ctrl+Shift+F9 | `answer_hotkey` | Focus the newest unanswered question with callback actions, or else the composer of the portal waiting for a reply |
| Ctrl+Shift+F8 | `hide_hotkey` | Hide all, or show all when everything is hidden, from any app; the panel and pause stay as they are |

Windows also has one notification-area **tray icon**, even when no agent
content is showing. Click it, or select it with Win+B and Enter: while a
question card is drawn, agents are running and zones are shown, this focuses
the newest question (as the answer chord does) and afterwards returns focus to
the app that was in front; otherwise it toggles the control panel. If the
question goes before the click lands, the panel opens. The app in front is one
look at the click: the first window, top to bottom, that is visible, not
minimised or cloaked, not topmost, not a tool window, unowned, not the HUD's
and not the taskbar or desktop; with none, Windows keeps focus. Its native
context menu offers **Answer next question** (default) while a click would
answer, then **Open panel** (otherwise the default), **Pause agents** /
**Resume agents**, **Hide all** / **Show all**, and **Quit**; each item shows
its chord, when one is bound, beside it. Every item supports keyboard
navigation. Pause opens the panel and suspends
agents; Resume closes it and resumes them. These commands run on the network
runtime like global chords, independently of the window event loop or agents.
Quit uses the normal clean shutdown path, without confirmation; relaunch
through Win+R `tze_hud` when installed, or its executable.
Windows overlays use the tool-window style to stay out of Alt+Tab and ignore
close requests such as Alt+F4. Use **Quit** from the tray.

The glyph shows paused, hidden, questions waiting, or normal, in that priority.
Its contrast follows the Windows taskbar's light/dark setting rather than the
HUD theme. The two-line tooltip reports question count (or Paused / Everything
hidden), followed by " · click to answer" while a left click would answer, and the names of agents connected or showing something, as in the
panel header. On installed Windows dev builds, [confirmed release lag](../operations/windows-install.md#update)
adds **Dev update available** before the agent names and a matching badge
on **System → Install update**. It leaves the glyph and click action unchanged.
Long names are ellipsized within the shell's UTF-16 limit.
Windows 11 initially places new icons in overflow; pin this one through
**Settings > Personalization > Taskbar > Other system tray icons**.

`/admin/status` reports `tray` with `registered`, `glyph`, `tooltip`,
`click` (`answer` or `panel`: what a left click does now), `all_hidden`,
`hidden_notice` (the pill's text, or null when no pill shows)
and native test identity, plus `session_locked` (locked or disconnected) and
`owner_away` (`{"away": bool, "locked": bool, "remote": bool, "display": "on"|"dimmed"|"off"}`).
`tray` and `owner_away` are null and `session_locked` is false off Windows.
Failed watcher creation leaves `registered` and `session_locked` false and
`owner_away` clear (`away: false`, `display: "on"`); a missing icon can
therefore be distinguished from overflow. Explorer restart re-adds the icon; an
unsuccessful registration is logged and retried at the next Explorer restart.
WTS lock, unlock and console/remote connection events plus power broadcasts
(`GUID_CONSOLE_DISPLAY_STATE` off/on/dimmed and `PBT_APMSUSPEND`/`PBT_APMRESUME*`)
update `session_locked` and `owner_away` without polling and drive away-aware
answer windows (holding unpresented answer-window cards and freezing visible
ones until the owner returns; explicit-TTL and action-less cards keep their own
schedule).

`/admin/status` reports the normalized display name of the open control
panel as `panel_display` (for example, `"DISPLAY3"`). It is `null` when
the panel is closed or no overlay display is known.

A global chord takes its keys from every other app while the HUD runs, so the
defaults are F-key chords; rebind one that clashes (Ctrl+Shift+F10 is also
JetBrains IDEs' "Run", and Ctrl+Shift+F8 its "View Breakpoints" on Windows). The pairing chord is not registered when the MCP port
is disabled. The control panel's Input card changes a chord while the HUD
runs: type it (`Ctrl+Alt+F9`) and press Enter. A chord another role has is
refused; an unbound hide chord's row is empty, and typing one binds it.
Otherwise Windows registers the new chord before the old one is
released, so a chord another program holds is refused and the old one keeps
working. The new chord is saved to `[runtime]`. Each chord row says
whether its chord is the default, saved to config, or lasts until restart
(no config file), and a changed chord has Reset.

The mouse wheel follows Windows' "lines per notch" setting, read on each
notch: a notch scrolls that many lines of the text under the pointer (the
portal transcript's line height, else the text node's, else 40 px), and the
"one screen at a time" setting scrolls one viewport. Touchpad pixel deltas
pass through unchanged. Off Windows a notch stays 40 px.

While an IME composes into a portal composer, the composition string draws
inline at the caret with a token-colored underline
(`portal.composer.preedit_underline_color`, default the caret color) and the
caret at the IME's cursor. It never enters the draft: only the committed
text does, and cancelling the composition leaves the draft as it was.

The pointer is a hand exactly where a primary press would act on a HUD
control: card action buttons and the card ×, each portal's × and unread
badge, OUTPUT links and Copy buttons, and the control panel's chips, tiles,
steppers, Reset and pressable rows (not its search or text fields). An
answered card's controls show the arrow; in safe mode all scene HUD surfaces
(cards, portals, dock, widgets, drag handles, and resize grips) are
click-through and show the arrow, while only the open control panel on its
monitor and any active system card show interactive cursors. Precedence, highest first: an active resize or
drag, a resize grip or edge, a pressable control, a drag handle (open hand;
a portal × in the header band shows the hand), OUTPUT or composer text
(I-beam), the arrow. The shape follows controls that appear or leave under a
resting pointer by the next frame, without pointer motion. The shape is
applied to the overlay window under the pointer, so it also shows on a
secondary display; the window the pointer left returns to the arrow.

Overlay clicks on card buttons, badges and scroll panes act without taking
Windows keyboard focus. Clicking a text editor (a portal composer or panel
search/edit field) or starting a portal OUTPUT selection takes focus
explicitly, so Ctrl+C reaches the HUD. The same rule applies to every
monitor. Publication never takes focus. When the HUD takes focus, it remembers
the external app that was active; nested HUD focus takes preserve that origin.
A tray-started visit remembers the app sampled at the click instead, since the
taskbar was active.
A keyboard card answer or the outer Esc returns to it only while a HUD window
still holds the foreground. Closing that app, or switching to a third app,
never causes another window to be raised. Sending a portal reply keeps focus
in its composer.

The answer chord targets the newest visible unanswered card with callback
actions, on whichever display it was placed; that display's overlay window
takes keyboard focus. With no such card it focuses the composer of the newest portal
waiting for a reply (shown, not degraded, its latest output published with
`expects_reply: true`; newest by that output's time), exactly as a click there
would: the draft and caret are kept and the origin app is remembered. With
neither it changes nothing. It transfers input from an open running settings
panel to the card or composer; it does nothing in safe mode. Tab/Shift+Tab
and arrows move among that card's actions, starting on the primary action (the
first that is not destructive, else the first); Enter/Space activates the
focused action, so chord then Enter takes the primary (a `url` primary opens
its link and ends the visit, without answering). Digits 1–4 activate the
corresponding action; a destructive action's Enter, Space or digit must be
held for `notification.action.hold.ms`, with token-styled digit
hints only during this chord visit and no change to button or label geometry.
A digit beyond the action count does nothing. Callback answers return focus;
a URL digit uses the same two-second per-action limit, leaves the card visible,
and finishes the keyboard visit. A replaced or expired card cannot redirect a
held key to a different card or the composer.

**Conversation drawer.** Drag the centered grip above the tabs to move the
drawer. Pick a project tab to resume its draft. The chevron advances to the
next conversation. With the portal focused, Alt+I returns to the composer,
Ctrl+K or Ctrl+PageDown cycles forward, and Ctrl+Shift+K or Ctrl+PageUp
cycles back. Enter sends and Shift+Enter inserts a newline. The composer
sits below the shared chronological transcript. A preview of the previous
speaker appears when the latest exchange is estimated to overflow.

Use Aa for text size, compact spacing, fill, restore and reset. Resize from
the lower right to keep the top left fixed. Minus leaves the tab row visible.
Select a tab to expand it. The hover × hides the drawer until fresh output.
The unread dot marks a tab with new output. The transcript has its own
unread count while reading older messages.

Esc unwinds one layer at a time: it leaves nested card/control focus, clears an
OUTPUT selection or link/Copy focus, or collapses a composer selection before
the outer Esc leaves the HUD. Esc never changes a composer draft: the text is
kept and returns when that composer is focused again. Each composer keeps its
own unsent draft, shown as text without a caret while unfocused, until it is
sent or its portal is cleared or reclaimed. In settings it cancels an edit/section or clears search
before closing. An answer-chord visit entered from another app uses Esc to
leave without answering. Key repeats, text and matching releases from a card
activation stay local; native focus returns after the activation key releases.

The control panel opens on the foreground window's monitor at that display's
scale. If the HUD or desktop is in front, or there is no foreground window,
it uses the pointer's monitor. A tray open uses the monitor at the icon
activation or context-menu invocation. The primary is the fallback when the
chosen monitor has no overlay. The panel stays on its display until closed
and chooses again on reopening. The hidden-content pill and pairing system
card use the primary.

The full-width pane contains a search field, quick-action tiles, and section
cards that scroll vertically. Its header line counts the agents connected or showing
something and what they hold ("3 agents · 2 portals · 5 zones · 1 widget")
and says "restart pending" while a saved setting waits for a
restart (Restart now is in System, Alt+8). The panel takes keyboard focus on
that display (if Windows refuses, the header says to click it). On close it
returns focus to the prior app if the HUD still owns focus. Typing searches
every row; Space continues the query after automatic
result focus. Arrows and Tab navigate, Enter acts on the best match, and Space
acts on an explicitly selected control. Esc clears the search, then closes.
The search text edits like a value field (below): Ctrl+A and Shift+arrows or
Shift+Home/End select, typing and Backspace replace the selection, Delete
deletes forward, and Ctrl+C/X/V use the clipboard, also while typing onto an
automatic result, which they leave unchanged. There, plain Left/Right still
change the result and Home/End still jump; in the focused search field with
text they move the caret. Paste converts line breaks and tabs to spaces;
search text is capped at 256 UTF-8 bytes, and text left as only spaces clears.
A failed search clipboard shortcut shows in the search field.
A row whose value differs from
its default (an override that matches the theme does not) shows Reset:
clicking it, or Delete on the row (not while typing in a field or the
search), puts the default back live and removes the key from the config
file. Visibility, Appearance, Advanced tokens, Input, Diagnostics and the
Agents answer-window row offer it; ports and widget boxes take a typed value.
Safe mode pauses agents globally while dimming only the control panel's monitor;
other monitors stay undimmed and click-through (any live preview from the panel
updates there without dimming or taking focus), and pausing without an open
panel dims and captures no monitor. Clicks outside the panel pass through to the
desktop. Closing the panel always resumes agents. While paused, the pause tile
and row turn caution-colored.

Value fields edit locally. Clicking a field or pressing Enter on a field result
selects its current value; typing replaces the selection. Left/Right move by
Unicode grapheme, Home/End move to either end, and Shift extends the selection.
Ctrl+A selects all; Ctrl+C copies; Ctrl+X cuts after a successful clipboard
write; Ctrl+V pastes at the selection. Backspace/Delete edit the draft. Paste
converts line breaks and tabs to spaces; Connect agent names keep their existing
lowercase name alphabet and 32-byte limit. Other drafts are bounded at 65,535
UTF-8 bytes; overflow is shown and saving waits for an edit that shortens or
replaces it. Enter saves through the row's existing validation and confirmation;
Esc cancels before clearing search or closing the panel. Moving away drops the
draft. Automatic search-result focus keeps typing and clipboard shortcuts out
of value editing until explicit selection. Clipboard access runs in the
background with one operation at a time; a delayed result cannot modify a
changed or reopened draft. Failed clipboard access leaves a cut intact and
shows feedback beside the field. Caret and selection stay inside the value box;
the caret stays steady so an idle panel needs no blink timer.

The Visibility card hides portals, zones or widgets for
the session; the Hide all tile (Alt+H) hides all of them and, when everything
is hidden, shows it all again. Hidden content is not drawn and takes no input
or focus; agents keep their leases and publications and are not told. While
anything is hidden and the panel is closed, a pill at the bottom right of the
primary display says what is hidden and which chord opens the panel (the
pause chord when Windows refused the panel chord, or Tray → Open panel when
both chords are refused). A restart shows everything. The hide chord and the
tray's Hide all / Show all make the same edit as the tile, with the panel open
or closed; the pill is always kept.

The Visibility card's **Hide from screen capture** (`[runtime]
exclude_from_capture`, default off, live and saved; Reset removes the key)
keeps every overlay window, and so the panel and the pill, out of screen
captures and shares (Teams, OBS, Snipping Tool, `BitBlt` with `CAPTUREBLT`,
Graphics Capture) while the owner's monitors still show it. Windows applies
`WDA_EXCLUDEFROMCAPTURE` to the primary and every secondary overlay, including
one opened on hot-plug or recreated after surface loss, before its first
present. It needs Windows 10 version 2004 (build 19041); below that the row is
disabled ("Needs Windows 10 version 2004 or later") and nothing is applied,
because older builds draw a black box instead. While the session is a Remote
Desktop session every overlay stays visible to captures (so the remote viewer
sees the HUD; a share started inside that session shows it too), and the
exclusion returns on console reconnect. Not covered: the tray icon and its menu
(Explorer's windows) and a photo of the screen; this is a view setting, not a
security feature, and agents are not told. `/admin/screenshot` is unaffected.
Search capture, share, screenshot, recording, OBS or Teams to find it.

The Agents card's **Questions wait for an answer** choice offers 15 s,
30 s, 1 min, 2 min and 5 min. Its detail is "How long a question card waits
before it hands the question back · Default" or "· Saved to config";
search question, choice, answer, timeout or wait to find it. A valid custom
config duration is also displayed. Keyboard arrows or a click save through
the normal atomic config writer, then apply live to the next accepted
publication on both planes. Reset removes the override and restores 1 min.
A failed save, including no writable config, leaves the live value and its
source unchanged and reports the error. This never changes existing or
already-scheduled cards, and explicit agent expiry always wins. Agents learn
the effective lifetime through existing `expires_in_ms`, with no setting or
schema field added to discovery.

The Agents card lists every paired agent, and any other agent that is
connected or shows something, with a status dot and what it holds (portals,
zones, widgets); the list follows agents as they come and go while the
panel is open. Opening an agent's row shows:

- **Clear** (asks first): removes everything the agent shows now, as a viewer
  dismiss would, without waiting on it. Clear is not a block: the agent's next
  publish is served, and a portal publish reports `reattached: true`.
- **Unpair** (asks first): removes the agent from `agents.toml`, so its PSK
  stops authenticating at once (a handshake already under way is refused);
  ends its gRPC sessions, even a hung one; and then clears its content.
  Unpairing the last agent reopens pairing.
- **Zones, Widgets, Portal, Admin**: grant or withdraw a whole class
  (`zone:*`, `widget:*`, `portal`, `admin`) in the allow list as it
  stands in the file. Withdrawing applies at once; granting asks first. A `*` entry is rewritten as the classes that
  remain when one is withdrawn; single-surface entries (`zone:subtitle`) are
  kept. MCP requests use the new list from the next call; a connected gRPC
  session keeps the grants it connected with until it reconnects (Unpair cuts
  it off at once).

**Connect an agent** (the Agents card's last row, the Alt+C tile, or the
pairing chord) opens pairing with a fresh one-time code and shows a setup
prompt to paste into any agent session, beside the agent's name (typing
replaces the suggested free name; lower case, digits and dashes), the code
and its countdown, the address agents should use (the tailnet IPv4 address
first, with the IPv6 one beside it when both are bound), whether it is reachable
(Tailscale up, Windows Firewall), and the grants (`*`, not admin). The prompt
says the HUD is reachable only inside the tailnet at that address, or at
either labelled address when both families are bound, its steps using the IPv4
one (only from this PC, at its loopback address, when Tailscale is down), and
that an agent that cannot reach it must stop and say so; it gives the
`POST /pair` call
piped into a `python3` step that saves the key to
`~/.config/tze-hud/<host>.psk` (mode 0600) and prints only the rest of the
reply, so the key never reaches the agent's output; then the MCP URL and
header, the five verbs and the content-only rule. It holds the code, never a
key. Enter (or Copy) puts it on the clipboard, first issuing a new code if the
shown one was used, expired or has under a minute left; the card then says it
is waiting, that the agent paired once it has, or that the copied code no
longer works. When Windows Firewall blocks tailnet agents, the Network row
links to Network › Remote agents: Enter on it leaves the card at that row.
With Remote agents off, the prompt uses the this-PC loopback wording and the
Network row says "Remote agents is off · Enter opens it", linking to the same
row; an open pairing card says "Remote agents is off: turn it on in Network to
pair from another machine", and `POST /pair` returns loopback `mcp` and `grpc`.
Clicking the name edits it; only Enter copies. New code replaces
the code. Esc goes back to the sections. While the card is up, the system card
stays away, even for a code replaced after wrong guesses; once it is left, a
replacement shows on the system card again.

The Network card shows the MCP and gRPC ports and Remote agents. A port is
typed in place (the first key replaces it, Enter saves, Esc cancels). In
search results, click the field or press Enter on it to start editing; the
caret and row hint show that typing will replace its value. Automatic result
focus keeps typing in search. Saving or cancelling retains the search;
Esc again clears it. Port changes are saved to `[runtime]`; it applies at the next start, so the row shows
"Restart to apply" and the running port, and Restart now counts it.
Changing the MCP port means paired agents must use the new one, so a
changed value asks first (the first Enter shows the warning, the second
saves). Remote agents decides whether the HUD listens on the tailnet
(`[runtime] remote_agents`, default on; the key is written only as `false`).
Its switch shows the setting in effect, never the firewall verdict. Off
applies at once: both ports stop listening on every Tailscale address, open
tailnet connections end (resident gRPC streams disconnect and their sessions
end; a pending MCP request returns), new tailnet connects are refused within a
second, and only agents on this PC can connect. Loopback agents are untouched,
firewall policy is not changed (a helper-owned `tze_hud (tailnet)` rule stays),
nothing prompts, and content remote MCP agents already published stays until
its TTL (clear it from Agents). Off also cuts remote `/admin` access until the
switch is on again. On asks first ("Let agents on your tailnet connect?
Windows may ask for administrator approval."), binds every current Tailscale
address on both ports, then reads the firewall: only when it blocks tailnet
agents does the elevated `--allow-remote` helper run (one UAC prompt). If the
prompt is declined or the helper fails, listening stays on, the row shows the
block with the helper's reason until the next firewall read, and a separate
Allow through Windows Firewall row runs the helper again; nothing retries by
itself. The detail says: only agents on this PC can connect (off); checking
Windows Firewall; tailnet agents can connect (by tze_hud's rule, "allowed by"
another rule's name, or "Windows Firewall doesn't filter them"); Windows
Firewall blocks tailnet agents; waiting for administrator approval; firewall
state unknown; or On · Tailscale isn't up. When the save fails, the switch
applies until the HUD restarts and the detail says it was not saved. Restart
and update handoff keep the saved setting. `--allow-remote` /
`--disallow-remote` only edit the firewall and never change the setting.

The Diagnostics card sets the log file's level, zone outlines and the frame
rate cap (choices from 30 to 240; `[runtime] fps` takes 1-240). Each applies at once and is saved to `[runtime]`; when the
save fails the change stays for the session and the row says so. A row
off its default (info, off, 60) has Reset, which returns it there and
removes its key. The cap
paces frames; load shedding keeps the startup rate.

The System card has Restart now (asks first; it lists what it applies, uses
the same health handoff as `POST /admin/restart`, and a failed restart keeps
this instance up and shows why), Install update (asks first; the signed
update path of `POST /admin/update`, on this build's channel, when this copy
is installed), Start with Windows (the per-user Run entry; installed copies
only), Open config file, Open log folder, the display profile and the window
(read-only: `[runtime].profile`, and `--window-mode`/`--width`/`--height` or
their `TZE_HUD_WINDOW_*` variables, each row naming its source; change them
in the config file or the launch arguments and restart), and the version.

If the replacement rejects the configuration before startup, Restart now and
`/admin/status` (`last_restart.error`) show the TOML line and column when
available. Open the config file, correct the problem and choose Restart now
again. The running HUD keeps serving while you edit. The replacement sends
no file contents, paths or stderr in this report. An older replacement or an
unexplained early exit can still show only an exit code.

The Layout card shows, per widget, its box as percentages of the display
("4%, 8% · 18×12%": x, y, width×height) and how long its content stays up.
Visible owner-placed `[[tabs.widgets]]` instances also reveal a hover-only move
handle (the same 32×4 dp rounded pill inside a 12 dp hit row, `space.s` above
the widget, clamped to the display) and a hover-only corner resize grip in the
corner facing the display centre (same dot mark and diagonal resize cursor as
`pip`; frozen to that corner for the whole drag). Dragging the move handle
repositions the widget within its current display; dragging the corner resize
grip scales it uniformly with the opposite corner pinned, clamped to the
display and at least 48 dp per side (a widget already smaller may keep its size
or grow, never shrink further). When a widget bundle's default SVG layers share
a natural viewBox aspect ratio, the drawn frame, hover target, drag handle,
resize grip, and aspect-locked resize all fit tightly to that natural ratio
(centered inside any mismatched configured box) rather than preserving phantom
letterbox space or locking resize to a stale ratio. Both update the live box immediately
(converting through the active UI zoom so the stored 100% layout matches the
drawn box) and save into the widget's `[[tabs.widgets]]` entry on release using
the same comment-preserving config writer as the Layout card; when saving fails
or no config file is active, the moved or resized box lasts the session and the
runtime logs why. The widget body outside the handle and corner grip stays
click-through and retains `tooltip_visible` hover; per-session dock rows
(`dock:*`) have no individual handles and move with the `dock` zone. Agents
still cannot move or resize widgets and receive no reposition events.
Move handles for draggable tiles, portal frames and primary zones are hidden
until the pointer enters the element or its handle. They draw a 32×4 dp rounded
pill in the theme's `color.on_surface.variant` role at `opacity.drag.hover`;
pressing or dragging uses `opacity.drag.active` and keeps the pill visible after
the pointer leaves. A 12 dp hit row contains the small pill, separated from the
card by `space.s` (8 dp); the continuous hover envelope includes that gap without
capturing it. The row clamps to the display edges. Portal header bands
keep their full input area and yield to header controls. Notification hover uses
the painted stack, including gaps, rather than empty logical zone space; bodies
remain click-through. Hover is local and repaints only on entry/exit, with no
polling deadline or agent event. Active drag uses the semantic primary outline,
`stroke.border.width` and `shape.l`. All sizes follow monitor scale × `ui.scale`.
The pip resize target and its existing corner dot mark remain separate.
Overlapping element bodies reveal the frontmost element's pill; this hover
selection does not change existing grip capture precedence.
Typing four numbers and Enter moves or resizes it at once (a box that does
not fit on the display is refused); "Clears after" (Never, 5 s ... 1 h)
caps each publication at that long after it was published, including what
shows now, unless the agent asked for less. Both are saved into the
widget's own `[[tabs.widgets]]` entry with the file's comments kept; when the
save fails the change lasts the session and the row says so. With a
`[dock]` table the card adds "Dock accepts" (the accepted types, read-only)
and "Dock clears after" (5 s ... 1 h, no Never; default 15 min). The
latter applies live from each instance's next publish, live instances keep
their expiry, and it saves to `[dock] auto_clear_ms` (Reset removes the
key). Dock instances get no per-widget rows. The
Layout card also gives each zone a display choice. Choose a connected monitor
by its current key to move the zone on the next frame and save it under
`[displays."<key>"]`, keeping the file's comments and other zone assignments.
"Primary (default)" removes the explicit binding; a named primary monitor
keeps its physical key. Missing or retired bindings remain labelled unavailable,
and a monitor unplugged before an edit is applied is refused rather than
redirecting the edit to another screen. If saving fails, the live change lasts
until restart and the row explains why; without a config file it is session-only.
You can also drag an existing zone grip to move the whole zone for this runtime
session. The shown `pip` zone also has a resize grip in its corner facing the
display centre (diagonal resize cursor): dragging it scales the zone with its
width/height ratio pinned and the opposite corner fixed, kept on screen and no
smaller than the `portal.window.min_*` tokens (a pip already below that size
may keep it, but not shrink further). The grip keeps its corner for the whole
drag. A resize is a session placement
like a move, with the same Reset and restart behavior. During notification drag, the border encloses the slots actually
shown (including the gaps), while the logical zone box and its movement limits
stay unchanged. Right-click the grip for the labelled Reset to default action;
its menu fits the originating display at that display's DPI times UI scale.
Press and release the same menu action to restore the ordinary box. Outside
click, timeout, focus/capture loss or a removed/hidden target dismisses without
activating content underneath. Restart also restores the ordinary box. Clear,
expiry and republishing keep the session placement. Zone moves/reset do not write saved geometry or emit agent reposition events.
Unassigned zones, explicit primary assignments and disconnected-display
fallbacks retain their primary-canvas grips. Connected-secondary zones keep
content and controls on that display, with no zone grip; dragging does not
change a zone's monitor. Notification titles/bodies remain passthrough, while
X/actions and their existing keyboard navigation keep their normal roles.
Native capture cancellation or focus loss on the captured window disarms its
Zone drag immediately, including a retained release under lock contention;
later Move/Up cannot finish it. Feedback settles through the existing scene
availability path. Crossing an overlay while still captured is not cancellation.

The Appearance card picks the theme and the sans, mono and serif fonts
(type a family name; an empty value or Reset gives the theme's), and
Subtitle backdrop: on sets `opacity.subtitle.backdrop` to 0.9, drawing a
`color.subtitle.backdrop` fill behind the whole subtitle zone so streamed
subtitles stand out; off removes the override (0 draws none). This optional
whole-zone fill is separate from the themed content-hugging pill. Agents send
nothing for it. Left/Right
on the theme, or Alt+T from anywhere in the panel, previews the next theme
live without saving it; Enter keeps it, and Esc, moving off the row or
closing the panel puts the saved theme back. A click on the theme keeps
its choice at once. Advanced tokens lists every
canonical token with its value and where it comes from (the theme, the
canonical default, or an override); typing a value of the token's kind
overrides it, an empty value or Reset removes the override, and "Reset all
overrides" removes every override but the theme. Overrides of other keys
written in the file (such as `portal.*` colors) are listed after the
canonical tokens and can only be reset. Each change restyles the
HUD on its next frame and is saved to `[design_tokens]` with the file's
comments kept; when the save fails (a read-only file) the change lasts the
session and the row shows the error and the path. The panel keeps its own
text legible whatever an override does. Zoom steps `ui.scale` by 10%
(−/+, Ctrl+− and Ctrl+= or Ctrl++ anywhere in the panel; Reset returns
to 100%), resizes zone text and chrome, portals, widgets and the panel, applies live and
saves; the panel itself stays between 0.75x and 3x so
it remains readable and on screen. The row's value is always the owner's
Zoom; when the Windows text size is not 100% its detail adds "Windows text
size 125% · effective 125%" (text size × Zoom), with "(held at 300%)" when
that product passes 3.0, and searching "text size" finds it. −/+ and Reset
change Zoom only.

A row whose value a flag or variable set is read-only and names it ("Set by
--mcp-port"), because a restart reuses the same arguments and environment.

Agents never see the panel: it is not in the scene, in MCP or gRPC results,
or in `/admin/screenshot`, open or as its closed notice pill. An idle
open panel draws no frames, except that Connect an agent redraws once a
second for its countdown. Its layout reads `control_panel.inset` and `control_panel.column.min_width` and the
semantic tokens of the active theme.

## Notification capture delivery

This proposal still needs Windows owner acceptance.

The UI-thread observer retains per-installation/per-press cancellation history
until the corresponding application edge is delivered. Every delivered left
edge consumes its receipt before control-panel routing, including panel-owned
presses and releases that never reach the scene. This prevents a panel click
from leaving history that disables the next notification action. Normal native Up and
valid synthesized release activate once; cancelled or retired-window edges and
late Up do not impersonate an action. Callback code borrows no scene/runtime
owner and forwards native messages; local feedback cleanup uses the existing
settle and lock-availability continuation, rendering only after actual mutation.
No new idle poll or timer is introduced. Ambiguous completed/active receipts,
mismatched history or bounded-admission failure disable notification actions
until a clean runtime restart. Valid reentrant histories may trigger that
availability limit; its frequency has not been measured. Unrelated pointer input
continues, and this source model does not replace held-press/release owner proof.
