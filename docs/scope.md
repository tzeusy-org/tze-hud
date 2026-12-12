# Scope and implementation status

The [vision](vision.md) sets the aim. Two questions determine how close the
HUD is to it.

| Question | Evidence to look for |
|---|---|
| Can a client complete the lifecycle on Windows? | [POC acceptance](#poc-acceptance) covers portals, zones, widgets, owner override and idle cost. |
| Can the owner leave it on through real work? | [Open owner checks](#open-owner-checks) include a normal coding day with 4–12 main sessions, correct answer routing and focus that stays where the owner puts it. |

Source, automated results and owner acceptance are separate. Record a pass
only for what the owner observed. Keep run details in PRs and beads, and
update the [tranche](#tranches) and owner checks when their status changes.
Every tranche must build, pass tests and boot the overlay.

Use the [API matrix](api.md#shape) for protocol support and the
[code map](architecture.md#where-changes-belong) for ownership. The roster
is a runtime view. Publishing and answering cards do not require hooks.

## Tranches

| Tranche | Scope | Status |
|---|---|---|
| T0–T4 | Remove obsolete governance, unused platforms, media, relay and scaffolding. Keep hard caps, lease lifecycle, Normal/Simplified rendering, flat tokens and reserved wire numbers. | Complete |
| T5 | [Five MCP tools and resident verbs](api.md#shape), paired identity, allowlists, shared errors and token budgets. | Complete |
| T6 | [Windows delivery](operations/windows-install.md), per-user install, pairing, firewall guidance and operator-only admin routes. Loopback and Tailscale by default, loopback only with Remote agents off. No relay or SSH dependency. | Source complete (`hud-i2e10.28`). Owner checks open. |
| T7 | In-process portal hub and direct scene rendering. Preserve MCP and token costs. Wire fields 13–17 reserved. | Source complete. Owner check `hud-lirh2.12` and reconciliation `hud-lirh2.13` open. |
| T8 | Reduce code and tests while preserving [invariants](invariants.md). | [Size targets](../scripts/ci/size_report.py) still open under `hud-3n24e`. |
| T9 | One overlay per monitor sharing a scene. EDID model and serial identify displays, with connector path for ambiguity. One global `ui.scale` multiplies per-monitor Windows scaling. | Partial. Display keys, live Layout editing and sleep/wake reassertion implemented. `hud-avr7s.4` waived. |
| T10 | Owner-directed 2026-10-05. [Themes and fonts](api/themes.md), token-only styling, live Appearance settings saved to config. Themes supply values only. | Partial. Zone and widget reviews complete (`hud-h51u7.4.6`, `hud-h51u7.8.6`). Follow-ups tracked separately. |
| T11 | [Control panel](api/controls.md) for owner settings, value sources, live vs restart changes, visibility and safe mode. No agent access. | Source complete (`hud-vniri`). Interaction and focus checks open. |
| T12 | Up to four choices, keyboard, chosen feedback, owner answer window and opt-in Claude Code AskUserQuestion hook. | Implemented (`hud-bz9bv`). Live acceptance open. Owner accepted 114/120 tokens (`hud-j7kxn`). |
| T13 | [Gesture checks](development/windows.md#hosted-overlay-gesture-check) on private Linux Xvfb and hosted Windows WARP. | Both tiers run (`hud-1dnk5.11`–`.16`). Required scenarios gate Windows delivery. |
| T14 | [Windows experience](https://claude.ai/artifact/YGF1BfiKtjfri3FxmQB68a), including focus, quick answers, client cost and session identity. | Partial. See [coverage](#windows-experience) and [owner checks](#open-owner-checks). |

**T7 size limit.** The owner-approved cap is 15,000 physical Rust lines,
including comments, blanks and tests across the same four groups (eight
files covering portal crate, driver, windowed portal and composer).
Exceeding it needs a new owner decision.

**T13 test boundary.** One attempt per scenario per sweep, only on a
harness-owned display or CI VM. Use observed readiness and read-only admin
diagnostics. A hosted card-link test can reacquire its target within the
original press deadline, with one native button submission at most per
intended press. Keep host identifiers out of tracked files. Graduation to
`GESTURES_REQUIRED` needs a PR citing ten consecutive main passes. Demote
on the first flake (`hud-ljhku.16`). Other scenarios are informational.

### Windows experience

T14 requires owner sign-off on each feature spec before implementation.
Land agent-visible API changes sequentially. Remaining work spans
`hud-ljhku`, `hud-ohgc9` and `hud-66nb0`.

- [Questions](api/publish.md) support scoped answers, short replies, links,
  copy, progress and non-default receipts. The owner accepted 77/90 tokens
  for ask-and-wait (`hud-ljhku.3`).
- [Desktop controls](api/controls.md) include the tray, pause, capture
  exclusion, hide chord, active-monitor placement, text scaling and Go to.
- [Widgets and dock](api/configuration.md#widget-dock) cover typed values,
  timers and session rows. The client layer includes a scoped background
  waiter and a CI skill budget.

## Windows acceptance recorded on 2026-12-12

- **Overnight visibility** (`hud-jm8nq.25`, `hud-jm8nq.26`). The owner saw
  a fresh card after overnight monitor sleep without restarting the HUD.
- **T10 zones** (`hud-h51u7.4.6`, `hud-h51u7.4.12`). The owner approved
  notifications, status pill and drag handles in all themes. The revised
  alert and wider subtitle passed in Tonal Glass. The owner waived their
  Classic and Blueprint rechecks.
- **Roster readability** (`hud-rf026.2`, `hud-jxrpi`). The owner confirmed
  larger labels on 4K with `3a6835e0`. Six controlled rows at 63 physical
  pixels each (150% scale) do not count toward the daily-use trial.

## Open owner checks

Each runs on the owner's Windows host and is never a merge gate; automated and
tier-W results narrow them but do not close them.

- **Acceptance session and daily use.** `hud-aovax` (2026-11-14 packet,
  plan A): the owner-only list stays owner-run; generic daily use with 4–12
  main sessions (`hud-b5zr9`). A live Claude Code turn checks hook-driven
  session mirroring and the existing writing cue settling when activity ends
  (`hud-x38zn.1`).
- **Delivery, network and install (T6).** Tailnet firewall UX (`hud-lgb6c.3`);
  pairing, autostart, update, UAC and Explorer behaviour; the late-bind pairing
  card transition.
- **Portal (T7).** The eleven-check rebuilt-portal check (`hud-lirh2.12`, partial)
  and final reconciliation (`hud-lirh2.13`); physical typing, local echo, drag
  and held-release; the last original zone-grip clause (`hud-3to0a`); portal
  OUTPUT reading: links, selection/copy, code ranges, cursors (`hud-ljhku.2`).
- **Monitors (T9).** Mixed-DPI and `WM_DPICHANGED` on the owner rig (`hud-670ds`);
  three 4K monitors at 150%, NVIDIA and DWM transparency; Windows scanout and
  multi-monitor presentation of the frame turn (`hud-ximtf.10`).
- **Visuals (T10).** Theme, density, motion, reply cue, markdown, timestamps.
- **Control panel (T11, T14).** Windows interaction and focus, opening the
  panel on each monitor by chord and opening it from the tray, and restart
  timing. The active-monitor placement is implemented by `hud-ljhku.12.3`.
- **Session roster and routing** (`hud-rf026.2`, `hud-rf026.3`). Check motion,
  focus when closing a row, hook-driven activity and unread marks alongside
  mirrored output. Confirm that actions affect only the intended session.
- **Choice cards (T12).** A live Claude Code question returned the selected
  HUD answer on `847cf272`. The `3a6835e0` run exercised terminal fallback.
  Press-to-answer timing remains open (`hud-bz9bv.3`).
- **One-tap idle nudges** (`hud-o4ixb.2`). Two controlled Claude Code
  sessions connected to the Windows HUD. The one with an unsent draft
  showed no nudge. Both ten-minute expiries passed without a wake. Check a real press,
  feedback timing, which session wakes, prompt cancellation and dismissal.
- **Windows experience (T14).**
  - Ask-and-wait on Windows (`hud-ljhku.3`); real multi-app focus with a
    browser and the feel of focus return (`hud-ljhku.1`).
  - Focused-window questions on three monitors, answer chord and Tab across
    displays, and the full-screen exception (`hud-ljhku.12.2`).
  - Go to session with Windows Terminal, VS Code, a classic console, a
    minimized window, background tabs and tmux (`hud-ljhku.15`).
  - Tray: a real tray click focuses the newest question and Esc returns to the
    previous app,
    Win+B Enter matches the click, menu chord labels on light and dark
    taskbars, a counted-but-undrawn card opens the panel (`hud-ohgc9.5`,
    `hud-66nb0.3`, #1684).
  - Hide chord and capture exclusion with Teams, OBS, Snipping Tool,
    multi-monitor and Remote Desktop (`hud-rf026.5`).
  - IME, scroll feel, motion and Japanese system fonts (`hud-ljhku.13`); text
    size at 125% (`hud-ohgc9.12`).
  - Kept-draft composer look and Esc focus return (`hud-ohgc9.4`, #1669); hand
    cursor over each control, panel and secondary monitor (`hud-ohgc9.3`,
    #1674); link feedback wording on cards and portals (#1678); 600 ms
    destructive hold feel incl. an urgency-3 card (`hud-ohgc9.6`, #1676);
    fresh-card press guard feel (`hud-ohgc9.1`, #1685).
  - HTTPS link default-browser foreground and card stays (`hud-bz9bv.8`).
  - Five-hour usage gauge: genuine Claude recordings and Windows
    fill/readout/hover/caution/clear and status-line latency (`hud-o4ixb.3`).
  - Overlay shell hygiene: virtual desktops, Alt+Tab, Alt+F4 (`hud-66nb0.1`).
  - Widget dock: dock rows and captions on the 4K monitors (`hud-ljhku.10`).
  - Client layer (`hud-ljhku.6`): the skill diet is in source. Still pending:
    the `install-tze-hud.sh` run from ai-bootstrap (PR63 merged), the fresh
    five-tool cross-repo discovery check, and MCP adapter acceptance.
- **Time-based.** Check the [answer window](api/publish.md) through display
  off, dimming, sleep and Remote Desktop transitions (`hud-rf026.1`).
  Explicit card lifetimes such as the ten-minute nudge follow a different
  clock rule. Hot-plug and overnight leases remain separate checks.
- **Measurement holds.** Publish-to-present on the Windows host
  (`hud-ddm2g`) and the delayed-subtitle witness (`hud-rnq52`, `hud-q26ya`).

## POC acceptance

The POC is done when this passes on the Windows overlay, each stage in one or
two calls within its [api.md](api.md) token budget:

- **Portal:** a session attaches, streams output, receives a typed reply
  (local echo, no round trip), and detaches; an abandoned portal is reclaimed.
- **Zones:** a notification shows for its TTL and disappears unattended;
  `delay_ms` content appears on schedule; a notification action reaches `hud_input`.
  The [latest-wins count guard](../crates/tze_hud_compositor/src/renderer/tests/zone_stack.rs)
  checks warm/unchanged/one-zone-update/unchanged shaping work (2/0/1/0).
  These are frame-path shaping counts, not all CPU layout or presentation costs;
  zero widget raster/upload work still leaves full-frame rendering and GPU work.
- **Widgets:** a typed parameter update re-rasterizes only that widget's SVG
  (the frame is still re-presented in full; no damage tracking).
- **Override:** safe mode and dismiss win with a hung agent.
- **Idle:** an idle HUD with content on screen uses ~0% CPU and redraws nothing.

After the POC passes, use it before planning more.

Adopt windowed damage tracking only if `hud-w2t3x` / `hud-ddm2g`
publish-to-present measurements identify full re-present as the bottleneck;
`hud-ko552`'s historical ~5 µs per `collect_text_items` call measures isolated
text collection, not a frame or present cost.

## Merge gate and testability

The merge queue is the development loop, so it is held to targets, not just
kept green. Changing a required check updates the `main merge queue` ruleset,
the [`ci.yml`](../.github/workflows/ci.yml) header and this section together.

Linux compile jobs install a SHA256-pinned mold linker through
[`install_mold.py`](../scripts/ci/install_mold.py).

- **Fast.** Keep 360 seconds as the per-run target for all required checks,
  including hosted-runner wait. Timing acceptance is nearest-rank p95 ≤360
  seconds over the last 20 chronological natural first-attempt `main`
  merge-group runs of `ci.yml`. Measure each run from `run_started_at` to the
  last required-check completion. Sort those wall times in ascending order
  and take rank 19 of 20. Select runs by creation time, with run ID breaking
  ties. Include failed, cancelled and incomplete runs in the selected cohort
  and use each original attempt. A passing cohort requires 20 complete,
  successful first attempts with all required jobs and timestamps. Report run
  IDs, count, p95, maximum and any failures or incomplete records. Suites
  that cannot fit run in the weekly performance workflow (`perf-budget.yml`)
  or in `windows.yml`, never in the required set. Twenty observations give 5%
  empirical tail resolution. The five cases investigated in
  [PR #1648](https://github.com/tzeusy-org/tze-hud/pull/1648) do not establish
  a cohort result. The original 460-second run remains a per-run miss.
- **Not queued.** Wall time is run time plus the wait for a hosted runner, and
  every job, PR push, merge-group build and main push draws on one shared
  pool. Required checks are three jobs (`static checks`, `cargo clippy`,
  `cargo test`); a new gate is a step in one of them, not a new job.
  Superseded PR runs are cancelled. A push to main runs the
  [Rust cache job](../.github/workflows/ci-main-cache.yml) to warm build
  dependencies for the protected Clippy and test jobs. Dependency advisories
  remain informational in PRs and the queue, with a fatal
  [daily advisory check](../.github/workflows/ci-advisories.yml).
  `windows.yml` keeps its informational idle measurement off PRs and runs its
  theme captures only when a PR touches rendered paths.
- **Repeatable.** A correct change passes on the first attempt. Nextest runs
  with `retries = 0`; a per-test retry override in
  [`.config/nextest.toml`](../.config/nextest.toml) names its reason and is
  tracked debt, not a fix.
- **Unattended.** No required check waits on a person, the owner's hardware or
  a live HUD. Pixels are checked by machine on llvmpipe (`just test-gpu`,
  `just render-scene`); the Windows build and WARP smoke in `windows.yml` are
  informational. Owner-host checks, including POC acceptance above, are never
  a merge gate.
- **Mirrored locally.** `just ci` runs the required gates in CI order;
  `just pre-push` runs the host-identifier check, fmt and the exact CI clippy command.

The size gate compares tracked physical lines against the branch merge base
locally and the tested merge's base in PR and merge-queue CI. It fails when a
mapped surface and metric grow and finish above their target plus signed feature
allowances. An over-target count may stay flat or shrink. The size report shows
physical totals for all surfaces and distance to target where a ceiling applies.
The [target table](../scripts/ci/size_targets.toml) maps the greenfield sketch's
logical-line estimates to current report surfaces. Each allowance cites the
owner-signed feature spec that granted it. Owner decision `hud-3n24e.32` also
allows a feature signed before #1714 merged at **2026-11-26 17:38:19 UTC** to
land with its measured growth above the effective ceiling. That entry records
the signed spec, signing time and decision. The check matches new entries to
the exact growth against the tested base and reports the applied amounts.
Subsequent landings keep the entries as history and compare their own growth.

Open delivery checks cover `just dev-run` (`hud-1dnk5.3`) and the
Windows-first quickstart (`hud-1dnk5.4`).

## Working rules

Preserve the [invariants](invariants.md) through removals and redesigns.
Change behavior deliberately, updating its contract, tests, API and
operational docs together. Keep reusable guidance here and run evidence
in PRs and beads. The design trees at `pre-reset-2026-10-02` stay retired.
The generic shape scanner reports `UNSHAPED` because it looks for those
trees. Use the [project index](../README.md) for the current documents.
