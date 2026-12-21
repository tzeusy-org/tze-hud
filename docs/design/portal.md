# Conversation portal proposal

[Open the interactive prototype](portal.html) from a local checkout in a browser.
It uses scripted replies and keeps drafts in page memory until reload.
The browser demo has no connection to the HUD or a model. The native HUD
now implements the [conversation drawer](../api/controls.md), including the
searchable Ctrl+K / chevron conversation picker, quote-into-draft action, and
expanded local latest-turn context preview with Escape reading-position
restoration. The walkthrough below describes the browser prototype.

## One exchange, one place

Keep a single chronological thread visible. A short right-aligned owner message
pairs with the next full-width answer. Show the session title and agent above
the thread. Use 16 px side insets on desktop and 10 px on narrow screens.
Keep the composer at the bottom, growing to a bounded height before it scrolls.
Use the [Tonal Glass roles and monitor scaling](../api/themes.md), with 16 dp
text on a 24 dp line for sustained reading. The prototype uses an opaque
reading surface to keep desktop content from competing with the words.

The [session goals](../vision.md) call for 4–12 concurrent sessions, immediate
local feedback and owner control. Group conversations in one
horizontal row of tabs under a separate drag strip. Keep one draft, selection and
reading position per live session. While visible, incoming messages mark
background tabs unread without switching tabs or taking focus.

## Try it

1. Type a question, use Shift+Enter for another line and Enter to send.
   Start drafting the next question during the reply. Send becomes available
   when the simulated reply ends.
2. Scroll up as more text arrives. Follow the latest only while already at the
   bottom. Use **Jump to latest** to resume. Quote a reply into the draft,
   edit it, then minimize and resume.
3. Press Ctrl+K, use the arrows and Enter to open Windows build.
   Switch back to check the original draft. Use Release notes for an empty
   thread and Test coverage for an offline draft. Reconnecting requires a
   separate send.
4. Narrow the window and repeat. The author and destination should stay
   identifiable without a second pane.

## Tabs and closing the drawer

Every conversation requires a nonblank `project` at creation. Show the project
first in the tab and Ctrl+K picker. Keep it visible when minimized. The topic
distinguishes sessions in the same project. Show the full project, topic and
agent on hover. Project is display metadata. Routing and drafts stay scoped
to the owning session even for identical project names.

Select a tab to resume its conversation. With a tab focused, Left and Right
cycle through conversations. Home and End select the first and last. The tab
row scrolls horizontally. The chevron and Ctrl+K list all conversations,
including those outside the visible row.

- **Minimize (−)** leaves the tab row visible. Incoming replies mark it unread.
- **Close (×)** hides the entire drawer, including the minimized bar. Keep the
  live sessions, history, drafts, placement and reading positions. Reopen on
  the first new assistant message in any tab, showing that tab without taking
  keyboard focus. Later chunks of a reply already underway, ACKs, holds and
  status changes must leave the drawer hidden.
- In this page, close and press **Alt+N** to simulate a new incoming message.
  **Alt+I** opens the last conversation manually. Reloading clears the demo.

## Focus the reply box

With the preview active, press **Alt+I** to focus the current conversation’s
reply box from the transcript, header or any other portal control. A minimized
conversation resumes. The draft, caret or selection and reading position stay
in place. Pressing the shortcut again leaves the selection alone. Close any
open dialog first. The shortcut does nothing during IME composition.

Keep this shortcut local to the focused portal in the native design. The
existing global answer hotkey can select a different waiting session or card.

## Size and density

Drag the strip above the tabs to move the portal within the preview.
The handle stays centered across the full portal
width as the title and unread count change. Tab to the handle and use the arrow keys to move
12 px or Shift+arrow for 1 px. The header buttons keep their normal actions.
Drag the bottom-right grip to resize. The top-left corner stays fixed, so
growth stops at the right and bottom edges. Move the portal up or left to
make more room. The size sliders use the same anchor.
Open **Aa** to change width and height independently with sliders or arrow
keys. **Fill window** temporarily expands the portal. **Restore size** returns
to the previous position and dimensions. **Reset** restores all preview defaults.

Start with **Compact spacing** to reduce the distance between lines and turns
while keeping 16 px text. The 13–22 px text slider also scales code and the
composer. The controls apply to every conversation until the page reloads.
The native implementation should keep the opposite corner anchored on drag
and apply display scaling to logical sizes: the 1440×1080 default is dp,
scaled by display scale and clamped to the work area. Preserve the native focused portal
resize shortcuts and leave global HUD Zoom independent.

## Formatting and context

Both sides compose plain Markdown. The preview renders fenced code with a
language label, inline code, bold, italics and indented quotes. HTML stays
literal. Copy code takes only the code. Copy and Quote use the original
Markdown. A draft remains editable source until sent.

The first word after the opening fence selects local syntax colors for Python,
Rust, JavaScript, TypeScript, Go, SQL, shell, JSON, YAML and TOML. Unknown or
unlabelled fences stay plain. The prototype recognizes common tokens with a
small lexer. Complex constructs such as nested comments, multiline strings
and embedded languages may be colored incorrectly. Copy code always reads the
original source. Neither highlighting nor resizing sends an MCP message.

When the latest turn from either side no longer fits in view, show its
single-line preview below the header. Both can appear. Open a preview for the
full formatted message, then Esc back to the same reading position. The
preview belongs to the viewer and costs no agent calls. Native rendering should
retain the last turn per speaker within the existing retention limit, even
when it falls outside the ordinary render window. Never fetch it by asking the
agent to repeat itself.

To reproduce the stress case, quote the Python example, add 40 lines and send.
Start a second long draft, scroll up, open the latest message from each speaker
and close with Esc. Check that the draft and reading position survive. Copy
code should preserve four and eight spaces in the two indented lines.

## MCP cost and recall

The [current tools](../../crates/tze_hud_mcp/src/schema.rs) are incremental.
Append only new text. Use a key for a bounded revision, such as a progress
line. Replacing a growing answer on every token retransmits its prefix and
can make total bytes quadratic. Prefer a complete turn or coherent batches.
A publish unit is not a turn ID. A future streaming client needs an explicit
turn boundary if multiple appends must form a single message.

Poll with a bounded wait, handle items by ID and surface, then ACK handled
IDs with the next poll. Keep empty polls in the adapter where possible.
The [token fixture](../api.md#token-budgets) measures the tool exchange.
Model-provider history and caching are separate client decisions.

There is no transcript read tool. The [portal hub](../../crates/tze_hud_portal/src/hub.rs)
defaults to 256 KiB retained and a 16 KiB render window. The retained units
are an in-memory view of the live portal. They cannot reconstruct an entire
model session after expiry, restart or trimming.

If recovery is needed, first use the originating client's history. A possible
future read operation would return a bounded tail for one owned live portal,
with speaker, stable unit ID, revision, text, older-page cursor and explicit
truncation. Scope cursors to the session and portal lifetime. Exclude drafts,
unpublished context and other sessions. Require separate review of permission,
lifetime, token budget and keyed revisions before adding any such API.
No new read or persistence behavior is part of this prototype.

## Native handoff

The [current session label](../api/identity.md) is optional and a portal
display name can override it. For native integration, provide the project once
at conversation creation and keep it independent of the editable title.
The prototype does not change the MCP schema.

Keep the [focus and IME guarantees](../api/controls.md). Ctrl+K is local to
the focused portal. Preserve the answer hotkey, Esc focus return, selection,
code copy, links and owner dismissal. The native × [hides the drawer](../api.md). Keep actual termination and expiry distinct from hiding. Respect safe mode
and explicit owner visibility settings over auto-reopen. Full history beyond
the native retention window requires a session-authorized history source.
No draft should cross a session boundary
even if an agent reuses a label. Keep the portal legible while moving it.
Check the initial bounds against cards and the dock on the intended monitor.

For native implementation, interleave local sends with agent output by
arrival order. Keep streaming updates on the same turn, including keyed
replacements. Anchor the reader by turn and text offset when reflowing.
A local echo means queued. Only the originating session's acknowledgement
can indicate receipt. If delivery is uncertain, show that state on the turn
and never resend automatically. The simulation omits transport and ACKs.

Before shipping, exercise two real clients with identical labels, delayed ACKs,
disconnects, long code, IME and Windows focus return. Verify mixed DPI, resizing,
dismissal during a stream, keyboard-only navigation, screen reader announcements
and idle cost. The browser does not exercise native window management.
