# Conversation portal proposal

[Open the interactive prototype](portal.html) from a local checkout in a browser.
It uses scripted replies and keeps drafts in page memory until reload.
There is no connection to the HUD or a model. The native portal is unchanged.

## One exchange, one place

Keep a single chronological thread visible. A short right-aligned owner message
pairs with the next full-width answer. Show the session title and agent above
the thread. Use 16 px side insets on desktop and 10 px on narrow screens.
Keep the composer at the bottom, growing to a bounded height before it scrolls.
Use the [Tonal Glass roles and monitor scaling](../api/themes.md), with 16 dp
text on a 24 dp line for sustained reading. The prototype uses an opaque
reading surface to keep desktop content from competing with the words.

The [session goals](../vision.md) call for 4–12 concurrent sessions, immediate
local feedback and owner control. Use the header as a switcher, keeping the
other conversations out of the reading area. Keep one draft, selection and
reading position per live session. A newly published message must never switch
the conversation or activate the window.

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

## Formatting and context

Both sides compose plain Markdown. The preview renders fenced code with a
language label, inline code, bold, italics and indented quotes. HTML stays
literal. Copy code takes only the code. Copy and Quote use the original
Markdown. This is a subset without syntax highlighting or full CommonMark
parsing. A draft remains editable source until sent.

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

Keep the [focus and IME guarantees](../api/controls.md). Ctrl+K is local to
the focused portal. Preserve the answer hotkey, Esc focus return, selection,
code copy, links and owner dismissal. Minimize preserves a live session.
Dismissal and expiry still end it. No draft should cross a session boundary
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
