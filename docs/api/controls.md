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

Windows has one notification-area **tray icon** even with no agent content.
Left-click (or Win+B + Enter) focuses the newest drawn question when agents are
running and zones are shown, returning focus afterwards to the prior foreground
window (topmost visible, unminimized, uncloaked, non-topmost, non-tool, unowned,
non-HUD, non-taskbar/desktop window at the click); otherwise it toggles the
panel (including if the question vanished before the click). Its keyboard-navigable
context menu offers **Answer next question** (default when clickable to answer),
**Open panel** (**Close panel** when open; else default), **Pause/Resume agents**,
**Hide/Show all**, and a separator before **Quit**, with bound chords beside each item. Pause/Resume/Hide/Quit run on the
network runtime independently of the window loop; Quit shuts down cleanly
without confirmation (relaunch via Win+R `tze_hud` or the executable). Overlays
use tool-window style to stay out of Alt+Tab and ignore Alt+F4; use tray **Quit**.

The glyph reflects paused > hidden > questions waiting > normal, matching
taskbar light/dark contrast (with a diagonal slash for Hidden and corner
cutouts behind Waiting/Paused badges). Its two-line tooltip shows question
count (or Paused / what is hidden), " · click to answer" when applicable, then
[confirmed dev release lag](../operations/windows-install.md#update)
(**Dev update available**, matching the **System → Install update** badge,
leaving glyph/click unchanged), and active agent names ellipsized to the shell's
UTF-16 limit. Pin from Windows 11 overflow via **Settings > Personalization >
Taskbar > Other system tray icons**.

`/admin/status` reports `tray` (`registered`, `glyph`, `tooltip`, `click`:
`answer`|`panel`, `all_hidden`, `hidden_notice`, native test identity),
`session_locked` (locked/disconnected), `owner_away` (`away`, `locked`, `remote`,
`display`: `on`|`dimmed`|`off`), and `panel_display` (normalized display name
like `"DISPLAY3"`, or `null`). `tray` and `owner_away` are `null` and
`session_locked` is `false` off Windows. Failed watcher creation leaves
`registered`/`session_locked` false and `owner_away` clear (`away: false`,
`display: "on"`). Explorer restart re-registers the icon. WTS lock/session and
power broadcasts (`GUID_CONSOLE_DISPLAY_STATE`, `PBT_APMSUSPEND`/`PBT_APMRESUME*`)
update state without polling and drive away-aware answer windows (holding
unpresented and freezing visible answer-window cards until return; explicit-TTL
and action-less cards keep their schedule).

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
takes keyboard focus. With no such card it focuses the composer of the newest
portal waiting for a reply (not hidden by the owner, not degraded, its latest
output published with `expects_reply: true`; newest by that output's time),
exactly as a click there would: the draft and caret are kept and the origin
app is remembered. If the drawer was closed with ×, it reopens on that
conversation first. With neither it changes nothing, and a closed drawer stays
closed. It transfers input from an open running settings panel to the card or
composer; it does nothing in safe mode. Tab/Shift+Tab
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

**Conversation drawer.** Drag the centered grip above the tabs to move; resize
from the lower right (top-left fixed). Tabs and controls (`›`, `Aa`, `−`, `×`,
and the `Aa` bar) are keyboard-focusable (Tab, Left/Right/Home/End on tabs,
Enter/Space) with hand cursor and hover/press feedback; `›` hides at one tab,
shows `+N` and an unread dot for off-page sessions, and opens the searchable
conversation picker. With the portal focused, Alt+I closes open drawer overlays
and focuses the composer, Ctrl+K toggles the keyboard-searchable picker (full
project/topic/agent labels; arrows/Tab/Home/End, Enter selects, Esc closes),
Ctrl+PageDown/Ctrl+Shift+K/Ctrl+PageUp cycle tabs, Ctrl+Shift+Q (or any Quote
button) quotes original Markdown into the active tab's draft locally, Enter
sends (restoring draft/caret on rejection; receipt reports Delivered on ACK),
and Shift+Enter inserts a newline. Compact latest-turn context strips appear
below the header when scrolled back or overflowing; activate a strip for a full
formatted local preview (Esc restores exact scroll and focus with zero agent
calls). Use Aa for text size (dp readout), compact spacing, fill, restore,
quote and reset; `−` collapses to the tab row; `×` hides until fresh output;
unread dots mark tabs and older-line reading.

Esc unwinds one layer at a time (Ctrl+K picker → expanded context preview →
`Aa` bar → nested card/control focus → OUTPUT selection/link/Copy → composer
selection → outer exit; search → close) without clearing unsent drafts (shown
without a caret when unfocused until sent, cleared, or reclaimed). Answer-chord
visits use Esc to leave; key repeats, text and matching releases stay local,
and native focus returns after key release.

The control panel opens on the foreground window's monitor at that display's
scale. If the HUD or desktop is in front, or there is no foreground window,
it uses the pointer's monitor. A tray open uses the monitor at the icon
activation or context-menu invocation. The primary is the fallback when the
chosen monitor has no overlay. The panel stays on its display until closed
and chooses again on reopening. The hidden-content pill and pairing system
card use the primary.

The full-width pane contains a search field, quick-action tiles, and section
cards that scroll vertically. Its header line prepends "Paused" in caution color while safe mode is active
(and on the Connect an agent subtitle), counts the agents connected or showing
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
anything is hidden and the panel is closed, a caution-styled pill at the bottom
right of the primary display (clear of the taskbar and status-bar) says what is
hidden and how to open the panel ("Open panel: <chord>", using the pause chord
when Windows refused the panel chord, or Tray → Open panel when both chords are
refused). A restart shows everything. The hide chord and the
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

The Network card manages MCP/gRPC ports and Remote agents. Ports edit in place
(first key replaces, Enter saves, Esc cancels; in search results click or Enter
to edit while automatic result focus keeps typing in search; saving/cancelling
keeps search, second Esc clears it). Port edits save to `[runtime]` for next
restart ("Restart to apply"); changing the MCP port asks first. Remote agents
(`[runtime] remote_agents`, default on; written only as `false`) shows the
configured state, never the firewall verdict. Off takes effect immediately:
tailnet listeners close, tailnet gRPC streams end, pending MCP calls return,
remote `/admin` closes, loopback stays unaffected, firewall rules stay intact,
and existing remote MCP content keeps its TTL. On asks first, binds Tailscale
addresses, reads the firewall, and runs elevated `--allow-remote` (one UAC
prompt) only if blocked; on decline/failure, listening stays on with a separate
Allow through Windows Firewall row (no auto-retry). Status details distinguish
off, checking, allowed (by `tze_hud`, another rule, or unfiltered), blocked,
waiting for UAC, unknown, and Tailscale down. Save failures remain session-only;
restart/update handoff preserves saved state; `--allow-remote`/`--disallow-remote`
edit only the firewall.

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
(`dock:*`) have no individual handles and move together via the primary-display
whole-dock handle (same hover-only pill above the painted dock rows, `shape.m`
active-drag outline, session-only placement, right-click Reset to default, and
click-through row bodies; secondary-display docks emit no handle). Agents
still cannot move or resize widgets and receive no reposition events.
Move handles for draggable tiles, portal frames and primary zones are hidden
until the pointer enters the element or its handle. They draw a 32×4 dp rounded
pill in the theme's `color.on_surface.variant` role at `opacity.drag.hover`;
pressing or dragging uses `opacity.drag.active` and keeps the pill visible after
the pointer leaves. A 12 dp hit row contains the small pill, separated from the
card by `space.s` (8 dp); the continuous hover envelope includes that gap without
capturing it. The row clamps to the display edges; a row (tile, widget or
zone) that would land on a shown alert banner flips below its element, so the
banner's controls keep their clicks; when there is no room below (an element
reaching the display bottom) the row clamps onto the element's own bottom edge
instead. Portal header bands
keep their full input area and yield to header controls. Notification hover uses
the painted stack, including gaps, rather than empty logical zone space; bodies
remain click-through. Hover is local and repaints only on entry/exit, with no
polling deadline or agent event. Active drag uses the semantic primary outline, `stroke.border.width`, and the
dragged zone's rendered corner radius (`shape.l` for tiles, `shape.m` for the
dock). All sizes follow monitor scale × `ui.scale`.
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
Press and release the same menu action to restore the ordinary box. `Esc`, outside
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
canonical default, or an override). Active overrides come first; every
other canonical token sits behind one "Other tokens (N)" disclosure, closed
by default, which Enter, Space or a click opens and closes (Left/Right
close/open). Search still finds the tokens inside it while it is closed;
resetting an override while it is closed moves focus to the disclosure.
Typing a value of the token's kind
overrides it, an empty value or Reset removes the override, and "Reset all
overrides" removes every override but the theme. Overrides of other keys
written in the file (such as `portal.*` colors) are listed after the
canonical overrides and can only be reset. Each change restyles the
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
