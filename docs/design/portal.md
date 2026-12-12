# Conversation portal proposal

[Open the interactive prototype](portal.html) from a local checkout in a browser.
It uses scripted replies and keeps drafts in page memory until reload.
There is no connection to the HUD or a model. The native portal is unchanged.

## One exchange, one place

Keep a single chronological thread visible. A short right-aligned owner message
pairs with the next full-width answer. Show the session title and agent above
the thread. Give the reading column about 70 characters per line at normal size.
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
