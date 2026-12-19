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
| T7 | In-process portal hub and direct scene rendering. Preserve MCP and token costs. Wire fields 13–17 reserved. | Source complete. Owner check `hud-lirh2.12` complete. Reconciliation `hud-lirh2.13` deferred. |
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
Land agent-visible API changes sequentially. Remaining work spans `hud-66nb0`
and consolidated T14 owner-check checklist `hud-voaz1` (migrated from closed
epics `hud-ljhku`, `hud-ohgc9`, `hud-rf026.2`, `hud-rf026.3`, `hud-ljhku.10`
and `hud-ljhku.12`).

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
- **Other recorded outcomes.** The answer window persisted at 15 seconds
  across restart and applied to a new question (hud-bz9bv.5). Key replacement,
  the shortcut conflict and the revised late-bind address check passed
  (hud-bz9bv.6, hud-jm8nq.20, hud-bhs4r). The custom-port leg was waived
  (hud-x38zn.5). The hook mirror, cross-repo discovery and native Claude HTTP
  checks have receipts (hud-x38zn.1, hud-ljhku.6, [#1855](operations/native-mcp.md)).
  Normal Claude HTTP exit cleanup remains open (hud-ajwd8). The owner waived
  the pairing-card before images and accepted the revised review
  (hud-h51u7.8.3, hud-h51u7.8.6).
- **Desktop.** Panel across three displays by chord and tray, Go to session, shell hygiene,
  IME, wheel and OS motion, browser link launch and capture/share passed
  (hud-ljhku.12.3, hud-ljhku.15, hud-66nb0.1, hud-ljhku.13, hud-bz9bv.8,
  hud-rf026.5). The capture RDP waiver does not cover the away clock.
  Preserve the physical replug waiver on hud-1pt5h.
- **Portal.** The eleven items passed or were resolved by design
  (hud-lirh2.12). Reading, selection colour and zone grip receipts are on
  hud-ljhku.2, hud-x38zn.6 and hud-3to0a. The delayed-subtitle investigation
  closed without recurrence (hud-rnq52, hud-q26ya). File a new bug if seen.

## Open owner checks

Use hud-aovax plan A and later individual verdicts. These checks do not
gate merges. Each waiver applies only to its stated criterion.

### Native acceptance matrix, 2026-12-12

The paired Windows dev HUD ran `3a6835e0c11947548d1d4642f72c57fffc8d2550`.
Admin reported three visible topmost 3840×2160 overlays, Windows text scale
1.0, remote agents on, capture exclusion off, safe mode off, and all five
chords registered. The 78 px widget rows match 150% scaling at the default
52 dp. Current per-monitor DPI, theme and config provenance are unverified.
One static progress row stayed drawn over five samples, uptime 24078–24106 s.
Frames stayed at 913 and two-second CPU samples ranged from 0 to 4.7%.
This does not cover the 60-second mixed-content idle scenario.

| State | Evidence or next check | Governing beads |
|---|---|---|
| Passed | Five MCP tools discovered. Two scoped progress rows drawn, only Blue waiting. Its answer returned to Blue. Gold had no input. Owner closed a separate row with × and confirmed app focus stayed. Closed scope ended while the other survived. | hud-rf026.2, hud-rf026.3 |
| Passed | Owner confirmed tray click moved focus and Esc restored it. Ctrl+Shift+F9 showed cues and Esc restored focus in a separate trial. After Alt+Tab and a mouse answer, the second app stayed in front. | hud-ohgc9.5, hud-ljhku.12, hud-ljhku.1 |
| Passed | Owner confirmed Focused window in Layout. Questions followed ordinary windows on primary, upper and right displays. An initial upper trial appeared on primary with foreground uncertain. A controlled repeat with the pointer elsewhere passed. Tab moved the highlight on the right. An F11 browser kept its question on the upper display. | hud-ljhku.12 |
| Passed | Owner approved the urgency 3 tap-then-hold repeat. One hold callback arrived. Physical duration was not measured. | hud-ohgc9.6 |
| Passed | Controlled refusal and recovery. An unheld extension returned NOT_HELD. Progress updated from 25% to 75%. A seven-second hold remained at four seconds and expired by eight. | hud-b5zr9 |
| Failed | Owner saw both progress rows but found text slightly small and could not drag them. Individual handles are absent by design. Caption tooltip appeared about 790 px beyond ×. | hud-voaz1, hud-845iv, hud-4c0hs |
| Failed | Win+B then Enter produced no visible focus cue for the owner. Icon activation unconfirmed. The card expired without an answer. | hud-voaz1, hud-o9bxt |
| Failed | [Hosted Windows](https://github.com/tzeusy-org/tze-hud/actions/runs/48960642027) at 3b1f7532 passed 36/37 fullscreen and 6/6 overlay. First portal poll measured 0.0 ms. Linux 04e112bb passed 34/34. | hud-2qm3s |
| Awaiting owner | Roster motion, hook-driven activity and unread saturation alongside mirrored output, sibling identity and targeted wake. | hud-voaz1 |
| Awaiting owner | Choice press timing after the live answer on 847cf272. Nudge press, feedback, wake target, cancellation and dismissal. Draft suppression and two unattended expiries passed. | hud-bz9bv.3, hud-o4ixb.2 |
| Awaiting owner | Tray labels and glyph on light and dark taskbars, undrawn question fallback. | hud-voaz1 |
| Awaiting owner | Secondary click-through, cross-display keyboard traversal, exclusive games and presentation mode, mixed DPI changes, transparency and scanout. | hud-1pt5h, hud-voaz1, hud-670ds, hud-ximtf.10 |
| Awaiting owner | Theme live apply, easing, density, reply cues, markdown and timestamps. Hand cursors, link feedback, 400 ms press guard, ordinary-card hold feel, 125% text. | hud-x38zn.3, hud-h51u7, hud-voaz1 |
| Awaiting owner | Genuine five-hour usage recordings, fill, hover, caution, clear and status-line latency. Held PR review, stale-head refusal, queue and reminder require a suitable authorized PR. | hud-o4ixb.3, hud-o4ixb.5 |
| Awaiting owner | Firewall blocked state, warning, UAC and loopback (#1830 is installed). Fresh-home pairing and isolated dev run need separate permission. Coordinate autostart, restart, Explorer recovery, Quit and updates with lifecycle work. | hud-lgb6c.3, hud-1dnk5.3, hud-1dnk5.4, hud-voaz1 |
| Awaiting natural occurrence | Screen off without lock, dim, sleep with and without sign-in, RDP with monitor off, lock and user switch with a waiting question. Explicit TTLs differ from the [answer window](api/publish.md). Check focus and recovery within one second after wake. | hud-rf026.1, hud-voaz1, hud-1pt5h.3 |
| Awaiting natural occurrence | Real 4–12 main sessions, attribution, interruptions, resource log and explicit daily verdict. HUD-day timings require hud-ywji8.1–.4 first. Keep simulated controls separate. | hud-b5zr9 |
| Owner check pending | Native conversation drawer, draft recovery, drag opacity and mixed-DPI sizing. | hud-h51u7.8.5, hud-lirh2.13, hud-ohgc9.4 |
| Remaining untested | TodoWrite progress (#1851) and direct row instructions (#1853) passed automated checks and require a later running build for owner observation. | hud-ywji8.20, hud-ywji8.23 |
| Remaining untested | Full mixed-content idle scenario, paced and burst publish-to-present percentiles after instrumentation. MCP receipt latency cannot establish presentation. | hud-ywji8.6, hud-w2t3x, hud-ddm2g |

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
