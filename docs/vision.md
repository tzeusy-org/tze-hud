# Vision

**One owner should be able to notice which session needs attention, answer
it, and carry on working.** Imagine writing code while several agents run.
One needs a choice. You can see who asked, pick an answer without hunting
through terminals, and keep typing. If the answer needs a diff, open the
review in the tool that owns it. When the work ends, you get the space back.

tze_hud gives models a small, fast MCP/gRPC API for that **real-estate
lifecycle** on a Windows desktop. Models describe what they want to show.
The runtime decides how to share the screens, responds to the owner locally
and enforces content lifetimes even when a client stops responding.

## What success looks like

- **One session can complete an exchange.** The reference case is a session
  portal. A cooperating client attaches, streams useful output, receives a
  short reply and detaches. The owner sees typing immediately and can dismiss
  the portal even if the client stalls.
- **Several sessions can coexist.** The daily-use target is 4–12 main coding
  sessions, excluding subagents. Routine activity stays glanceable. A question
  identifies its source, and the answer goes back to that session alone.
  Closing one session leaves the others working.
- **Leaving the HUD on is cheap.** A static scene needs no continuous redraw.
  A small change should cost little to send and little to draw. A model
  never has to spend tokens to keep an animation moving.

The [Windows proof of concept](scope.md#poc-acceptance) tests the lifecycle.
[Daily use](scope.md#open-owner-checks) asks whether the owner actually wants
to leave the HUD enabled through a workday. A scripted demonstration can
exercise the mechanics. Only the owner can judge daily use.

## The real-estate lifecycle

| Stage | Client intent | Runtime responsibility |
|---|---|---|
| Discover | Find usable surfaces and current holdings | Return a small, deterministic answer scoped to the caller |
| Claim | Publish to a named surface or attach a portal | Admit or refuse explicitly and resolve contention |
| Fill / update | Send content or typed values | Coalesce replaceable state and reuse unchanged work |
| Interact | Receive an answer or acknowledge queued input over MCP | Give immediate local feedback and route the answer to its publisher |
| Hold | Renew content that still matters | Apply the surface's lifetime rules |
| Release | Clear content or end a session | Release the caller's holdings without disturbing peers |
| Reclaim | No client action required | Enforce expiry, disconnect rules and owner override |

## Choosing a surface

The session portal remains the first priority, followed by ambient zones
and widgets. For any given message, use the smallest surface that lets the
owner act.

| Need | Surface |
|---|---|
| Follow a live exchange and type a short reply | **Session portal** with cooperative output and a local composer |
| Notice an outcome | **Named zone**, such as a subtitle, status bar or notification |
| Choose an option or send a short answer | **Notification card** with callback or reply actions in a notification zone |
| Track a changing value | **SVG widget** with typed parameters, placed by the owner or held in a session's dock row |
| Point at a region of the active window or display | **Spatial callout** (`callout:overlay`), click-through with a finite TTL and live follow |

The **session roster** is the runtime's view of scoped sessions in the dock.
It can show who is waiting without a model publishing a status message.
Client hooks can add activity signals. A model does not draw its own row.
See the [dock contract](api/configuration.md#widget-dock) for grouping,
overflow and marks.

## Design principles

1. **Keep models out of the frame loop.** The runtime owns layout, z-order,
   visibility, rendering and animation. Clients supply intent without screen
   coordinates or styling, with two narrow normalized `0..1` exceptions: agents
   granted `callout` may publish ephemeral, click-through spatial callouts in
   normalized `0..1` coordinates relative to the foreground window or a display,
   and `image` blocks in declarative block cards may attach normalized `0..1`
   vector annotations (`box`, `ring`, `spot`, `arrow`) relative to the rendered
   image rectangle. Measure work on changes and while idle.
2. **Make token cost an API metric.** Aim for one or two small, deterministic
   calls per stage. Return what the caller needs next. Use the
   [token budgets](api.md#token-budgets) to check the cost.
3. **Choose the protocol by traffic.** MCP supports discovery, one-shot
   publishing, portals and input. Resident gRPC sessions publish to zones
   and widgets, upload resources and receive lifecycle notices. A new
   high-rate stream needs a concrete consumer. Keep acknowledged transactions,
   coalesced state and droppable events [distinct](invariants.md#2-three-message-classes-kept-distinct).
4. **Respond locally.** Hover, press, focus and typing never wait for the
   model. Publication alone never activates a window. An explicit owner
   press can bring a matching session window forward. The HUD never moves or
   resizes other windows; read-only on-demand window-bounds observation runs
   only while a window-anchored callout is active.
5. **Catch attention and link out for depth.** Keep decisions short. Send
   sustained reading, review and editing to the originating tool. A session
   projects its own output cooperatively, without terminal scraping.
6. **Respect the owner's screens.** Render natively per monitor. Preserve the
   primary layout and let the owner direct questions to the active display.
   Respect display scale, Windows text size and the owner's UI scale. Resolve
   visuals from canonical tokens, theme and owner overrides. The owner can
   change themes and fonts without restarting.

## Trust model

One owner pairs their own agents. A pre-shared key identifies an agent and
its allowlist. Several sessions can share that pairing. A session label
helps the owner recognize a question. The [session ID](api/identity.md)
routes calls, holdings and input. Clients that omit it share the agent's
unscoped context.

The owner can hide content, dismiss it, pause agent activity on the HUD or
revoke access. Hiding preserves state. Explicit release frees space.

A client crash leaves the usual lifetime rules in force. Use finite lifetimes
for unattended cleanup. An indefinite hold on a zone or portal can survive
a crash until cleared. The trust model assumes cooperative agents under one
owner. It provides no isolation against a hostile client sharing a pairing.

## Non-goals

- Live video, audio, WebRTC, GStreamer or clocked media synchronization.
- Mobile, glasses, VR, macOS or Linux deployment, and accessibility bridges.
- Multi-tenant governance, privacy redaction, quiet hours or a policy engine.
- A window manager, browser shell, general notification engine or UI framework.

Public agent-owned tiles stay outside the API until the entry criterion in
`hud-x1wuq` is met. Internal scene tiles still support the renderer.

## Keeping the project small

Require a current user before adding an abstraction. Keep contracts short,
test what an owner or client would notice, and leave investigation notes in
PRs. Remove unused paths when deferring a feature. Git preserves the old
implementation without making every build carry it.

## Technology

Rust, Tokio, tonic, winit, wgpu (D3D12/Vulkan) and resvg.
[Architecture](architecture.md) maps the Windows runtime and the clients
that drive it. Linux and WSL support development, agents and isolated tests.
