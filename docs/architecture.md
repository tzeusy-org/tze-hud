# Architecture and code map

For contributors finding the owner of a behavior before changing it. The
Windows `tze_hud` app hosts both agent protocols and owns the overlay, scene,
input and rendering. Agents send intent; they do not run the frame loop.
The three surfaces and their contracts are in [api.md](api.md); current
implementation gaps are in [scope.md](scope.md).

[Observed] Links point to interface owners rather than a full call graph;
`just ci` fails when one no longer resolves. Update affected rows and
flows when ownership or observable behavior changes. Planned behavior belongs
in scope; historical designs at `pre-reset-2026-10-02` are not requirements.

## Live previews

The [mailbox](../crates/tze_hud_scene/src/live.rs) holds one replaceable candidate,
one decode in flight and the current preview outside scene versioning and static
resource storage. The session owns ingress and the publication owns placement.
A pixel wake reuses a cached build on just the pip display. An ordinary wake or
due timer wins over that shortcut. The [renderer](../crates/tze_hud_compositor/src/renderer/live.rs)
uploads changed generations, and the live reservation follows the final submit
through GPU retirement. See [the wire contract](api/live-preview.md).

## Runtime flow

```mermaid
flowchart TD
    Agent["Paired agent"] -->|"MCP /mcp"| MCP["McpServer: five HUD tools"]
    Agent -->|"gRPC HudSession"| GRPC["HudSessionImpl: resident session"]
    Owner["Owner keyboard / pointer"] --> INPUT["Windowed input and shell"]
    MCP -->|"portal verbs"| HUB["PortalHub: transcript, replies, liveness"]
    HUB --> DRIVER["PortalDriver"]
    MCP -->|"zone / widget verbs"| SCENE["Shared SceneGraph: leases and content"]
    GRPC -->|"admitted operations"| SCENE
    DRIVER -->|"portal tile and nodes"| SCENE
    INPUT -->|"local feedback / override"| SCENE
    INPUT -->|"composer submissions"| HUB
    SCENE --> COMP["Compositor: text, SVG, images, chrome"]
    COMP --> WINDOWS["Primary and secondary overlay surfaces"]
    HUB -->|"portal replies"| MCP
    SCENE -->|"notification actions"| MCP
    MCP -->|"answer or queued input"| Agent
```

The production frame turn is [`FrameTurnState::run_frame_turn`](../crates/tze_hud_runtime/src/pipeline.rs):
widget registration, timed sweep, animation/prune, fallback fonts, markdown then
truncation prime, composer drain, idle decision and backend build/result accounting.
The windowed [`frame_work`](../crates/tze_hud_runtime/src/windowed/frame_work.rs)
adapter plans under the scene lock and releases it before surface submission.
A secondary retry can reuse the previous build at matching scene and geometry
versions and dimensions. The compositor reuses prepared text for consecutive
encodes of the same build and target. Hardware windows poll after submission.
Software adapters and headless targets wait for completion.
On multiple displays, an unchanged primary with current hover geometry can
acknowledge the scene without presenting again. A full turn with only a
secondary submission still contributes one degradation sample. Winit owns
settle and OS presentation.
[`HeadlessRuntime`](../crates/tze_hud_runtime/src/headless.rs) uses the same turn
with explicit fresh-readback demand and its original input-response boundary.
The [`event-loop harness`](../crates/tze_hud_runtime/src/windowed/event_loop_harness.rs)
runs real settle followed by that turn; GPU-free construction reports renderer
absence, while its opt-in dev backend performs real offscreen builds/submissions
against the harness scene. Local GPU completion proves neither Windows scanout
nor owner acceptance.

The runtime returns per-frame telemetry to its caller and records cumulative
session totals with bounded recent latency samples; the collector retains no
frame history. Headless benchmarks own their artifact samples separately.

These are ownership/data-flow arrows, not Cargo dependencies. Startup and
network wiring live in the [app](../app/tze_hud_app/src/main.rs),
[windowed runtime](../crates/tze_hud_runtime/src/windowed/mod.rs), and its
[network bootstrap](../crates/tze_hud_runtime/src/windowed/network.rs).
The API handlers are
[`McpServer`](../crates/tze_hud_mcp/src/server.rs) and
[`HudSessionImpl`](../crates/tze_hud_protocol/src/session_server/mod.rs).

### Follow one question through the HUD

Suppose two sessions share one pairing. One asks a question while the
other continues working. Follow these boundaries to diagnose a missing
card, a wrong recipient or a stale row.

| What to check | Where the decision happens |
|---|---|
| Who asked? | The [MCP server](../crates/tze_hud_mcp/src/server.rs) resolves the paired agent. The [session registry](../crates/tze_hud_mcp/src/scopes.rs) separates its callers by session ID. A label is for display and can change. |
| Why is a row waiting? | The [scene's dock view](../crates/tze_hud_scene/src/dock.rs) derives waiting from unanswered cards. A linked sibling contributes to its primary row while retaining its own input. The [compositor](../crates/tze_hud_compositor/src/renderer/widgets.rs) draws the row. |
| Where did the answer go? | [Windowed input](../crates/tze_hud_runtime/src/windowed/input_dispatch.rs) handles the press locally. An [armed publish](../crates/tze_hud_mcp/src/publish_wait.rs) can return the answer directly. Otherwise the publishing session reads and acknowledges queued input with `hud_input`. |
| What ends the interaction? | [Session release](../crates/tze_hud_runtime/src/mcp.rs) clears scoped work. After adapter death, a [local watcher](api/identity.md) requests release after 30 seconds unless a successor has reclaimed the session. Existing content lifetimes still apply. An expired card does not prove that a session ended. |

For the wire rules see [session ownership](api/identity.md) and
[answer delivery](api/publish.md). The [HTTP session tests](../crates/tze_hud_runtime/src/mcp.rs)
exercise scope release. The [event-loop harness](../crates/tze_hud_runtime/src/windowed/event_loop_harness.rs)
covers row close, collapse and activity marks.

## Where changes belong

[Observed] The [workspace manifest](../Cargo.toml) contains eleven core
crates, the canonical app, five examples and a separate integration package.

| Owner | Responsibility and entry point |
|---|---|
| `app/tze_hud_app` | Canonical binary, CLI, config selection and operator startup actions: [main.rs](../app/tze_hud_app/src/main.rs) |
| `tze_hud_runtime` | Window/event-loop lifecycle, protocol wiring, portal driver, shell (including the [control panel](../crates/tze_hud_runtime/src/shell/control_panel/mod.rs) model and its sections), deadlines and operator services: [lib.rs](../crates/tze_hud_runtime/src/lib.rs), [windowed](../crates/tze_hud_runtime/src/windowed/mod.rs) |
| `tze_hud_scene` | Shared scene graph, tiles/nodes/zones, leases, agent identity, the owner's visibility set and per-agent holdings and Clear: [SceneGraph](../crates/tze_hud_scene/src/graph/mod.rs), [visibility](../crates/tze_hud_scene/src/graph/visibility.rs), [agents](../crates/tze_hud_scene/src/graph/agents.rs), [lease](../crates/tze_hud_scene/src/lease/), [config](../crates/tze_hud_scene/src/config/) |
| `tze_hud_mcp` | Discover, publish, clear, hold and input tools, with caller-scoped authorization and shared errors: [tools.rs](../crates/tze_hud_mcp/src/tools.rs); per-session ownership: [scopes.rs](../crates/tze_hud_mcp/src/scopes.rs) |
| `tze_hud_protocol` | Protobuf schemas, resident session lifecycle, zone/widget publication, resource uploads, termination cleanup and lifecycle notices: [proto](../crates/tze_hud_protocol/proto/), [session_server](../crates/tze_hud_protocol/src/session_server/mod.rs) |
| `tze_hud_portal` | `PortalHub` state, pure scene-node renderer and resolved visual tokens: [hub.rs](../crates/tze_hud_portal/src/hub.rs), [render.rs](../crates/tze_hud_portal/src/render.rs), [tokens.rs](../crates/tze_hud_portal/src/tokens.rs) |
| `tze_hud_input` | Hit testing, focus, pointer/keyboard processing, scrolling and composer editing: [lib.rs](../crates/tze_hud_input/src/lib.rs) |
| `tze_hud_compositor` | GPU draw/present, text shaping, markdown, widget rasterization, per-display targets and the control panel's layout and drawing: [lib.rs](../crates/tze_hud_compositor/src/lib.rs), [control_panel.rs](../crates/tze_hud_compositor/src/renderer/control_panel.rs) |
| `tze_hud_config` | Validated config, profiles, zone/widget definitions, design tokens, themes and agent-file loading: [lib.rs](../crates/tze_hud_config/src/lib.rs) |
| `tze_hud_widget` | SVG templates, parameter types and widget rendering support: [lib.rs](../crates/tze_hud_widget/src/lib.rs) |
| `tze_hud_resource` | Content-addressed resources, upload validation, widget asset storage and resident-memory accounting: [lib.rs](../crates/tze_hud_resource/src/lib.rs) |
| `tze_hud_telemetry` | Frame timing and telemetry aggregation: [lib.rs](../crates/tze_hud_telemetry/src/lib.rs) |
| `tests/integration` | Cross-crate behavior, POC acceptance and token footprint: [manifest](../tests/integration/Cargo.toml). Crate-scoped checks do not compile this separate package. |

## Boundaries that matter

**Identity and deployment [Observed].** The app loads `agents.toml` beside
its config; pairing adds an agent with a hashed PSK, and the control panel
unpairs agents and edits allow lists, both through one
[`AgentStore`](../crates/tze_hud_runtime/src/agent_store.rs) writer. The
panel's [Connect an agent](../crates/tze_hud_runtime/src/shell/control_panel/connect.rs)
opens [`Pairing`](../crates/tze_hud_runtime/src/pairing.rs) and copies a setup
prompt through [`clipboard`](../crates/tze_hud_runtime/src/clipboard.rs). Its
Network, Diagnostics and System cards go through
[`RuntimeControl`](../crates/tze_hud_runtime/src/shell/control_panel/runtime.rs),
which saves `[runtime]` with `tze_hud_config::set_runtime`, sets live values
in [`LiveSettings`](../crates/tze_hud_runtime/src/launch.rs) (read by the
compositor loop only when they change), and names each value's source. The
Agents answer-window row saves first, then updates `LiveSettings`' shared
[`PublicationDefaults`](../crates/tze_hud_scene/src/publication_defaults.rs)
atomic handle. Windowed startup creates that handle before either server and
threads the same clone through MCP config/ToolCtx and gRPC SessionDeps/session
state. Each action-notification admission snapshots it once into the existing
absolute deadline. Immediate MCP admission uses a lease-checked single-zone
write; delayed admission retains that deadline in the scheduled mutation. Neither
path retimes existing content, and changing the default does not wake rendering.
The
Layout card edits widget instances in the scene and their `[[tabs.widgets]]`
entries (`tze_hud_config::set_widget`). Its zone-to-monitor choices share a
private [`DisplayControl`](../crates/tze_hud_runtime/src/shell/control_panel/displays.rs)
with the main thread: topology publication supplies selectable overlay keys
and only aliases the all-connected hardware matcher resolves uniquely; owner
edits coalesce until the next event-loop turn, and the existing display publisher
updates the compositor layout, scales and operator status without hardware
rediscovery. `set_zone_display` uses the same serialized atomic config writer
and retains comments; a failed save keeps the live change for this session.
The Input card's chord changes go
through [`ChordControl`](../crates/tze_hud_runtime/src/shell/control_panel/chords.rs)
to the Windows hotkey thread. The Appearance and Advanced tokens cards, and
edits to `[design_tokens]` in the config file (watched by
[`appearance::watch`](../crates/tze_hud_runtime/src/appearance.rs)), go
through `Appearance::apply`: it restyles zones and re-resolves widget SVGs
in the scene and publishes the new token map in `LiveTokens`, which the
compositor and main thread take on their next turn. The windows report each
monitor's scale factor to `Appearance::set_display_scales`; the token map
carries `runtime.px_scale` (monitor scale × Windows text size × `ui.scale`,
the last two held to 0.5–3.0 by `tokens::effective_scale`). The policy builder
and compositor token resolvers use that factor to convert logical sizes to
physical pixels. MCP and gRPC share
[`SharedAgents`](../crates/tze_hud_scene/src/config/agents.rs).
A resident stream's cleanup owner joins its upload worker, clears only its
origin's still-owned active and scheduled publications, wakes affected
presentation and notification waiters, and releases admission. The same owner
runs after EOF, receive timeout, explicit close, unpair or handler cancellation.
Reconnects use fresh authenticated `SessionInit`; connected safe-mode
`SessionSuspended` / `SessionResumed` notices remain. Local portal and internal
lease orphan grace stay with their existing scene/runtime owners.

Resident raster uploads capture the pairing's opaque authorization during
registration. Allow-list edits keep that identity; a successful Unpair or
re-pair revokes it before the live directory changes. Full-byte validation
runs outside locks. Store capacity, one immutable decoded raster and the
pairing's first grant commit under resource admission and the short live-pairing
guard. Equal validated uploads share the retained allocation and CPU charge;
digest-only reuse requires that pairing's matching grant. SVG/font behavior
retains its existing path. Resident static-image admission checks the live grant
and static-image zone allowlist before immediate commit or future scheduling.
Scheduled application rechecks the grant. Active and scheduled records retain
the store's immutable pixel allocation and pairing as runtime-only provenance;
serialized and typed snapshots convey no raster authority. The compositor reads
only admitted resident provenance into a separate GPU cache; generic tile, icon
and MCP lookups cannot use it. Pixels stay in the resource store with one CPU
charge, while GPU admission, degradation and eviction retain the renderer's
existing policies. Pairing removal/replacement wakes rendering, and revoked
rasters are excluded before zone selection. The
[resident raster witness](../scripts/ci/resident_raster_witness.py) captures
configured-zone pixels through the paired canonical binary on private Xvfb and
in hosted Windows CI, binding the running build identity to its checkout.


Network listeners bind loopback and local Tailscale-interface addresses
([`net_addrs`](../crates/tze_hud_runtime/src/net_addrs.rs)).
[`http::route`](../crates/tze_hud_runtime/src/http.rs) keeps `/pair` and
admin-authorized `/admin/*` outside the five MCP tools. Installation, firewall,
restart and signed-update semantics belong in the
[Windows runbook](operations/windows-install.md), not in agent payloads.

**Release awareness.** The [app monitor](../app/tze_hud_app/src/dev_release.rs)
runs on the network runtime for installed Windows dev builds. It waits on
the same handoff gate as the listeners, compares public release metadata
and shares one in-memory flag with System and the tray. It cannot initiate
an update. See the [check cadence and evidence](operations/windows-install.md#update).

**Orderly replacement.** Restart and verified self-update share the
[handoff](../crates/tze_hud_runtime/src/operator/handoff.rs). When both
builds support transfer, the parent locks the scene and portal hub after
the child's first frame and the configured dock's first measured layout.
It passes a bounded snapshot through inherited
stdin. The child revalidates each primary against its own agent directory,
rebuilds leases and content against its own configuration, then returns a
one-time receipt on the readiness connection. The parent signals shutdown
before unlocking. A failed transfer leaves the old instance serving.
The child still waits for the single-instance mutex before binding ports.

A compatible child advertises support for a failure category in its ready
report. The parent can then append one category to the private pipe packet,
independent of the optional session snapshot. The child maps that category
to fixed guidance only if it has no installed-update success receipt of its
own. Earlier peers use the original two fields. No log lines or error strings
cross this boundary.

**Operator diagnostics.** [`graph/holdings`](../crates/tze_hud_scene/src/graph/holdings.rs)
visits borrowed ownership metadata beside the scene's real publication, lease,
scheduled publication and orphan owners. `PortalHub::visit_holdings` exposes
only live authenticated keys and reclaim metadata. Both readers work from
metadata they borrow and leave cleanup to the runtime. Runtime [`operator/diagnostics`](../crates/tze_hud_runtime/src/operator/diagnostics.rs)
collects them through separate nonblocking locks into the bounded admin-only
projection; ordinary agent discovery stays unchanged.

The widget loader captures typed failures in its existing scan, and
`scene_startup` carries them beside SVG assets. The font builder retains its
actual load/fallback observations in `TextRasterizer`; the compositor getter
supplies the first configured initialization to one runtime `StartupDiagnostics`.
That state freezes after fonts finish, independently of global log suppression.
Missing producers and lock contention are qualified explicitly. The existing
`hud_admin.py doctor` curates the authenticated status metadata into a validated
3072-byte result envelope while retaining its owned-child deadlines, cleanup and
first-failure diagnosis. This path adds no sampler, persistence or render wake.

**Windows desktop presence.** The existing hidden top-level display-watcher
window/thread owns the tray icon, native menu, Explorer restart recovery and
WTS session notifications. [`displays`](../crates/tze_hud_runtime/src/windowed/displays.rs)
routes messages; [`shell_presence`](../crates/tze_hud_runtime/src/windowed/shell_presence.rs)
and its native owner keep shell resources off the window loop. A latest-only
snapshot on the network runtime reads the panel's connected-or-showing agent
set and live question state after existing work notifications. Session-registry
membership notices also refresh the roster on connection and every cleanup path,
without waking the renderer. The observer posts only changed tray state to its
window. There is no tray polling timer or additional
message thread. Native commands feed the existing panel task; Quit triggers
the normal shutdown callback. Shutdown removes the icon and unregisters WTS
before releasing window-owned resources. `/admin/status` exposes `owner_away`.
The [window lifecycle](../crates/tze_hud_runtime/src/windowed/lifecycle.rs)
applies transitions to the scene. While the owner is away, the scene holds
new answer-window cards and freezes the remaining window on visible ones.
Explicit TTLs and the caller's `wait_ms` deadline keep running. See
[publication timing](api/publish.md) and [invariant 1](invariants.md#1-arrival-time-is-not-presentation-time).

**Portal state [Observed].**
[`PortalHandle`](../crates/tze_hud_mcp/src/server.rs) shares one hub, clock
and per-agent input Notify registry between MCP and
[`PortalDriver`](../crates/tze_hud_runtime/src/portal.rs).
The production composition root creates one injected clock for the scene and
complete handle before MCP, driver, agent control and pause control clone it.
The driver owns one `(agent, portal id)` binding map for incarnation, tile/lease,
native surface descriptor and local feedback. The [drawer](../crates/tze_hud_runtime/src/portal/drawer.rs)
shares screen bounds across live conversations. Parked tiles keep their leases
and drafts but are excluded from rendering, picking and the visible portal
diagnostics. Labels never route input. Each live tile has a chronological
document ordered by hub sequence, including local replies. The compositor
returns measured wrapped rows to the FrameReady drain. Wheel and paging
operate on the transcript while the composer stays below it.
A uniquely identifiable visible plain-text row anchors append, reflow and rolling
head trim. Repeated identical lines without a unique visible anchor keep their
pixel offset, clamped to the retained range; this does not guarantee original
turn identity. Measured origin corrections rebase the native smoother once, so
ordinary wheel easing never animates a reading coordinate through a new origin.
The hub accepts up to 16 KiB per publish, and the renderer preserves each unit
within the existing 16 KiB rolling output window without a smaller per-unit cap.
Timestamps, separators and the writing caret share that window; overflow trims
its oldest UTF-8 bytes, preserving the newest output tail. Resize
completion broadcasts member geometry and optionally persists it after unlock.
Detach revokes while
scene-owned; hub tombstones and scene terminal state retain missed-lock cleanup.
There is no deferred lease-revocation queue or driver-only clock setter.
Safe mode serializes SharedState → scene → hub, preserves healthy idle/hold
remaining time in the hub, and gates portal output admission under that same hub
lock. Guards are released before notifications. Resume signals main-work
readiness once; pixels still wake only after mutation.
Timed portal work has two providers: Hub (render/cue/liveness/input expiry) and
scene lease lifecycle. Immediate stale/terminal reconciliation stays separate.
They retain SceneChange, AnimationDeadline and TtlDeadline wake accounting. Composer admission commits
input and reply history under the hub lock, then signals the owning agent after
unlock. Windowed text submissions use the tile binding and complete handle;
the private tile/text route resets submitted history to the tail once. Unknown
tiles and known refusals produce no accepted input or history. Notification activation returns either an agent readiness callback or an owned
encoded URL. Pointer and keyboard producers deliver it after scene/shared-state
unlock; queues remain authoritative for callbacks. `shell/link.rs` owns the
dedicated Windows COM/ShellExecuteExW worker (non-Windows logs a no-op).
Scene activation owns transient per-publication/index two-second attempt
debounce; retirement prunes it. Links create no agent input or chosen exit.
Input readiness is separate from render/main-work wake delivery. `hud_input`
arms the agent Notify before checking retained action and portal queues, releases
model guards before awaiting, and rechecks once at its unchanged absolute deadline.
An active finite poll defers only its own agent's idle degradation, including a
first attachment during that wait. Per-request ownership drops on return or
cancellation without writing future activity; explicit upstream degradation,
reclaim, clear and input expiry keep their existing semantics. Zero portals add
no periodic runtime wake. Local accepted replies and truthful rejection feedback
bypass output pacing once. Winit drains deferred keyboard work before the
portal drain in the same maintenance turn. Hub reply history owns the echo;
the raw-tile queue/store renderer and periodic draft flush are removed.
Notification input retains Callback versus human-X Dismiss through MCP
serialization. Only a validated X that removed its exact publication emits the
runtime kind; callback auto-removal, TTL and clear do not.
Scene `graph/overlay.rs` owns serde-skipped session zone placement keyed by
zone ID; `graph/zone_ops.rs` owns effective policy, placement and human reset.
The shared scene resolver preserves rendered edge anchoring for compositor
geometry and runtime drag admission. Windowed `portal.rs` distinguishes Tile
and Zone capture/release: only Tile completion reaches persistence. The human grip menu clears live Zone placement directly;
the saved element-store contract remains unchanged.

Scene `graph/zone_ops.rs` owns notification-key validation, publisher-scoped
replacement and selective clear. `graph/timed.rs` cancels matching delayed
notifications. `SceneGraph::activate_notification` validates the exact publication and snapshots
its existing `merge_key` into `PendingAction` for callback activation before
removal or finite exit. URL activation resolves the same indexed live action
and returns its parsed serialization without changing publication lifetime.
MCP retains that value in `ActionItem` through serialization and ACK. Pointer
and keyboard callers share this producer; neither hit regions nor zone records
need a second routing-key field. MCP tools and gRPC lifecycle verbs validate
before lease renewal or scheduling and use the same scene contracts. Generic
widget contention and portal ownership remain with their existing owners.
The stdio adapter owns callback nonces and option D stale-cancellation
behavior for its linked hook-card scope (`hud-rf026.3.2`).
The hub is keyed by authenticated agent and portal id; its time-dependent
operations take injected time. The driver materializes scene tiles, mirrors
liveness onto leases, and connects composer submissions back to the hub.
The pure renderer builds scene nodes and `PortalSurface` descriptors directly.
The driver applies them through checked scene calls; it no longer builds or
decodes protobuf render batches. The hub owns cue-expiry repaints and retained
unread counts. Composer drafts, selections and carets remain in the runtime
input manager; only submissions enter the hub. The manager keeps an active draft
and one kept draft per unfocused composer node; Esc and blur keep a nonempty
draft, and `drafts()` is the one reading behind admin `draft_chars` and the
compositor's caretless kept-draft text. Matching refocus restores
text/caret/selection under the current suspension and placeholder configuration. Removed nodes lose their saved
state. The input layer returns direct `ComposerOutcome` results, with consumed-key
status separate and local capacity/suspension detail retained in `EditOutcome`.
Native `PortalView.input_history` is rendered through projection markdown and
ordinary scene text; its timestamps, grouping and dividers remain unchanged.
The full `(agent, portal id)` key remains authoritative for routing and input
ACKs. Scene and composer metadata preserve `text-stream://portal/{agent}/{id}`
when the agent has no slash and the result fits the scene's 256-byte limit;
otherwise they use `text-stream://portal-tile/{tile UUID}` for that live tile.
This internal alias adds no limit to configured agent ids and does not change
the hub's 128-byte portal-id limit or pairing validation.

**Input and reclaim [Observed].** Local input is handled by the
[windowed keyboard](../crates/tze_hud_runtime/src/windowed/keyboard.rs) and
[input dispatch](../crates/tze_hud_runtime/src/windowed/input_dispatch.rs)
paths. Focus, local feedback, portal submissions and acknowledgements stay with
the runtime and MCP owners; there is no resident input or frame-telemetry feed.
Resident termination, local portal grace, lease expiry and human override keep
their distinct lifetimes; regression anchors are in [invariants.md](invariants.md).


**Configuration and pixels [Observed].**
[`RuntimeContext`](../crates/tze_hud_runtime/src/runtime_context.rs) supplies
startup profile limits. Themes resolve defaults → selected theme → explicit
overrides ([`themes`](../crates/tze_hud_config/src/themes.rs)); font and theme
choices currently take effect at startup. Per-monitor overlays share a scene
in physical desktop coordinates
([`displays`](../crates/tze_hud_runtime/src/windowed/displays.rs)); `[displays]`
keys come from EDID identity in
[`monitor_identity`](../crates/tze_hud_runtime/src/windowed/monitor_identity.rs). Do not infer
live theme switching or full logical-DPI scaling from
the presence of helper modules; their status is recorded in [scope.md](scope.md).

## Constraints that make the code larger

[Observed] A from-scratch build that knew only the API would be smaller in
these eight places. Each is deliberate; remove one only with its constraint.

- **Hand-drawn control panel.** The panel is drawn with the HUD's own
  primitives and theme tokens, not a UI toolkit: the vision's non-goals
  exclude a UI framework ([vision](vision.md), T11 in [scope](scope.md)).
  Code: [renderer/control_panel.rs](../crates/tze_hud_compositor/src/renderer/control_panel.rs),
  [shell/control_panel](../crates/tze_hud_runtime/src/shell/control_panel/mod.rs).
- **Hand-rolled HTTP server.** One request per connection, no keep-alive or
  TLS, on loopback and tailnet addresses; that is smaller than adopting a
  framework such as axum. Code: [http.rs](../crates/tze_hud_runtime/src/http.rs),
  listeners in [mcp.rs](../crates/tze_hud_runtime/src/mcp.rs).
- **Widget raster fast path.** SVG layers within a small primitive subset are
  compiled once and redrawn straight through `tiny-skia` (`ab_glyph` text),
  skipping the per-update XML parse; other layers keep the `resvg` path. Work
  must be proportional to change ([vision](vision.md)).
  Code: [widget.rs](../crates/tze_hud_compositor/src/widget.rs).
- **Durable widget assets, one resident ledger.** Operator widget SVG assets are
  re-indexed and budgeted at startup so they survive restart. Resources, widget
  sources, widget rasters and fonts share one resident-memory ledger with an
  aggregate cap and a cap per class.
  Code: [runtime_widget_store.rs](../crates/tze_hud_resource/src/runtime_widget_store.rs),
  [resident_ledger.rs](../crates/tze_hud_resource/src/resident_ledger.rs).
- **Dragged zone placement survives clear.** A zone moved by its grip keeps
  that slot through clear, expiry and republish for the session
  ([invariants §3](invariants.md#3-the-runtime-owns-the-screen-the-human-override-always-wins)).
  Code: [zone_ops.rs](../crates/tze_hud_scene/src/graph/zone_ops.rs).
- **Skill examples parse in a test.** The `hud-projection` and `th-hud-publish`
  skills are installed outside this repository, so their documented calls go
  through the production argument parser in CI (CLAUDE.md, user-scope install).
  Code: [skill_examples.rs](../crates/tze_hud_mcp/tests/skill_examples.rs).
- **Gesture harness, tiers L and W.** Owner-directed (T13 in
  [scope](scope.md)): agents drive the real binary with real OS input.
  Code: [hud_gestures.py](../scripts/ci/hud_gestures.py).
- **glyphon pinned to 0.8.** glyphon 0.9+ needs wgpu 28+ and Rust 1.92+, so it
  moves only with a wgpu and toolchain upgrade. Code: [Cargo.toml](../Cargo.toml).

## Verification and navigation

[Observed] [README](../README.md) maps the local `just` commands to CI.
[Invariants](invariants.md) links behavior contracts to tests;
[Windows development](development/windows.md) records platform differences.
Use [QUICKSTART](QUICKSTART.md) to run a session and
[Windows installation](operations/windows-install.md) to operate the shipped
app. Headless/llvmpipe tests, Windows WARP captures and owner-host acceptance
provide different evidence; none alone establishes all three.
