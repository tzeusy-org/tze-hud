# Testing with parallel agents

Give each agent a separate Git worktree and Cargo target. Use the same offline
dependency store and Python environment. Keep writable build output, nextest
reports and working files private to the checkout. When using a managed target,
follow the [source freshness policy](source-freshness.md). Keep one Cargo writer
per checkout, including IDE checks.

The app and render example [track the checkout's Git revision](../../tools/cargo_revision.rs).
A linked worktree has its own HEAD file and usually a loose branch ref in the
common Git directory. A commit in another loose branch can leave a warm app
build fresh. For a packed branch, Cargo also watches the refs directory to
detect the first new loose ref. Changing the local HEAD refreshes the
embedded revision. The render example also tracks its index and rendering
inputs to report uncommitted changes.

## Pick the smallest useful run

| Goal | Command |
| --- | --- |
| Check one Rust package | `just test --offline -j 2 -p tze_hud_protocol` |
| Run a named Rust test | `just test -p benchmark summing_counts_is_exact_integer_addition` |
| Run a Python test without compiling Rust | `just test --suite python-user-test test_mcp_headers_needs_a_bare_host` |
| Check the test infrastructure | `just test --suite python-tools` |
| Run all Python suites | `just test-python` |
| Inspect affected packages and tests | `just test-affected --print-only` |
| Check edits relative to the merge base with origin/main | `just test-affected --jobs 2` |
| Check specific window gestures on Linux | `just gesture widget-hover card-keyboard` |
| Validate the full committed tree | `just gate` |

Repeat `--package` or `--suite` to select their union. Filters are literal
substrings, matched against nextest names, pytest node IDs or unittest IDs.
Multiple substrings use OR. Zero matches across the selection fail. A bare
filter still discovers every language. Supply a package or suite to avoid that
work. Affected runs use the same runner offline. Pass a base revision explicitly
when the checkout has no origin/main.

For window input, list scenarios with `python3 scripts/ci/hud_gestures.py --list`.
`just gesture` builds the app under the checkout's build lock, then runs
the requested scenarios together on a private Xvfb display under the GPU lock.
Leave out the names to run the default set. Check the first failed step in
`test_results/gestures/<sha>/`. A busy status snapshot has null geometry.
Wait for the scene to be available before checking that a control disappeared.

Rust suites are `rust-workspace`, `rust-integration` and
`token-footprint`. The last runs the two measurements and baseline check and
does not accept case filters. Selecting the benchmark package includes headless
calibration cases and, without case filters, the measurement check. Python suites
are `python-user-test`, `python-user-test-performance`, `python-scripts-tests`,
`python-scripts-ci`, `python-tools` and, when present, `python-tests`.

## Size the workers

Start with `-j 2` for a small package on a shared 20-CPU host. Use `-j 1` when a
dozen agents need to start together or memory is tight. Leave the default for
a full test pass or an isolated large build. The default requests half the
process's available CPUs, rounded down and bounded to 1–12. A positive
`CARGO_BUILD_JOBS` can further limit compilation.

A single worker runs suites serially. With more workers, Python processes
overlap one Cargo build at a time. Nextest and Cargo use the remaining slots.
The user-test pytest workers collect the same IDs and execute disjoint slices.
Results print in plan order. The reported time for a sharded suite is the
longest worker time.

## What shares capacity

On Linux the runner, gate and cooperating build recipes use kernel file locks
under `~/.cache/tze-hud/capacity/`. Agents using the same home directory share
these limits across clones and worktrees. Read `capacity:` lines on stderr for
the resource blocking a command, worker counts and seconds spent waiting.

1. Editable Rust commands acquire the selected target first. Use the normal
   worktree `target/` or set `CARGO_TARGET_DIR` explicitly. A target hidden
   behind a custom Cargo configuration can evade coordination. Keep a target
   exclusive to one checkout even when no other writer is active.
2. Each command takes up to its requested slots from the CPUs in its affinity
   mask. A partial grant starts immediately. A saturated command waits for
   any eligible slot. A slot limits scheduled jobs. Tests, compilers and
   drivers can create additional threads or child processes.
3. The runner uses nextest's GPU filter on the selected cases. CPU-only
   selections bypass the GPU lock, including filtered runs of mixed crates.
   A GPU selection holds the lock for the invocation of nextest. The gate
   holds it for phase 3, including calibration. The `gpu` group also runs one
   case at a time within each suite. The runner caps llvmpipe workers at four.
   Mark GPU cases in the mixed window harness and hit-test modules with
   `gpu_` and verify both nextest suites after editing the group filter.

Only one full Cargo gate runs at a time under the same home directory. A
queued gate checks for a matching pass again on entry. The separate landing
lock serializes integration within a clone. Private build directories under
`~/.cache/tze-hud/builds/` avoid exhausting memory-backed temporary storage.
Allow space for the gate alongside the dependency cache and each worker's
target. Keep [target retention](source-freshness.md#retention) bounded.

Locks release when the last holder exits. Leave the lock files in place.
Direct Cargo, IDE builds, other users and separate hosts need independent
coordination. A queued GPU selection can still hold CPU slots and its target.
Admission time is outside the suite timeout. An internal Cargo lock wait
after admission consumes the normal timeout.

Linux hook tests create a private directory per shard under `/tmp`. This keeps
socket names short and prevents a setgid worker directory from changing the
permissions the adapter checks. The large Cargo targets stay on disk.

## Keep runtime tests independent of host load

- Give each file test a `tempfile::TempDir`. Put missing paths there too.
  Keep the guard until writers, readers and background workers have exited.
  Pass a private settings lookup to the startup parser. A mutex around
  environment changes still leaves unrelated readers exposed.
  In runtime unit tests, implicit logs belong to the writing thread and
  disappear when it exits. Pass explicit paths for cross-thread log checks.
  In Python use `TemporaryDirectory` and pass arguments and settings to the
  entry point. Exercise the real command with a private child environment.
  When testing a forced shutdown, have the parent set the child's `TMPDIR`
  and wait for any surviving workers before deleting it. A process killed
  with `SIGKILL` cannot remove its own nextest manifests.
- Bind loopback port zero and pass the live listener to the server.
  To check that two instances can coexist, keep the first listener open
  while creating the second. On shutdown, wait for the actual connection,
  session and listener tasks. Reserve released addresses without listening
  while checking that connections are refused.
- For a panel action, subscribe to the panel's test progress before checking
  the resulting model or effect. Use `test_progress::wait_within` when a
  fixture has a specific hang limit.
- For the window loop, subscribe to `observe_main_within` before inspecting
  pending work. For scene contention, observe the actual availability worker
  before dispatch, release the held guard, then check the delivered generation.
  Keep the timeout as a hang guard. An elapsed timeout never proves success.
- In a headless test of windowed scroll or caret motion, call
  `Compositor::enable_windowed_animations` before the first frame and pass
  the same `TestClock` used by the scene. Advance it between frames. Inspect
  `effective_tile_scroll_offset_local` for the displayed position during a
  scroll and compare it with the target once the animation settles. Ordinary
  headless rendering still snaps to the target. The clock override is per
  compositor and available only in test and dev-mode builds.
- Input repeat and multi-click windows use Tokio time. Pause it before
  injecting a sequence and advance it explicitly across the boundary.
  Advancing the scene clock alone leaves Tokio time unchanged.
- Supply `PointerEvent.timestamp` to replay a held touch grip at specific
  offsets. Exercise down, move and release on the same nonzero device.
- In the headless network harness, drive the client and
  `HeadlessEventLoopHarness::wait_for_wake` together. The single driver
  checks the real state after a wake. A pending wake can come from a
  different request. For a stalled gRPC peer, check that peer's actual
  reply capacity. For an external change visible on the next panel refresh,
  advance Tokio time on a current-thread runtime and resume before waiting
  for real network traffic.
- Run `just test --offline -p poc_demo only_busy_input` to check the retry
  window, backoff and original input deadline. The HTTP client uses in-memory
  streams so paused Tokio time can advance without racing a socket. Run
  `just test --offline -p poc_demo zones_and_widgets` for the real loopback
  exchange. It checks the retained Ship action before the demo acknowledges
  it and verifies that the next poll is empty.
- After dispatching a large Markdown miss, use `wait_for_worker` before
  checking the cache and rendering hit-only frames. It observes the
  requested worker epoch. An inline parse has no worker to wait for.
- In a worker test, wait for completion of the exact operation. A file watcher
  can deliver the previous event twice. A restart can publish its result
  before it releases the busy flag. Check the source and outcome for reloads
  and use `Busy::observed` for the worker exit when testing a retry.
- For the load harness, run
  `just test --offline -p widget_publish_load_harness wait_for_expected_acks`.
  The paused clock checks both arrival orders for the last reply, closure
  while a reply is outstanding and a partial response before the deadline.
  Register the wake before inspecting state and check the count again
  before reporting a missing reply.

The shared gate checks session removal while the scene clock is frozen.
For the remote switch it checks the connection cut, listener exits and a
successful rebind. The one-second switch measurement ends when cleanup and
both accept loops finish. It excludes OS delays when probing closed ports.
To check the one-second bounds on a quiet Linux host, run the optimized
cases separately. The release build can take several minutes.

```bash
TZE_HUD_PERF_ASSERT=1 .venv/bin/python3 tools/_capacity.py -- \
  cargo test --release --locked --offline -p integration --test it -- \
  poc_acceptance::dock_adapter poc_sessions_on_one_pairing --test-threads=1 --nocapture
TZE_HUD_PERF_ASSERT=1 .venv/bin/python3 tools/_capacity.py -- \
  cargo test --release --locked --offline -p tze_hud_runtime --lib -- \
  remote_agents_off_ends_tailnet_grpc_streams remote_agents_switch_cuts_and_rebinds \
  --test-threads=1 --nocapture
```

## Local fleet measurements

On 2026-12-20, a Linux host with 20 available CPUs, 23 GiB RAM and mold ran
102 invocations across separate Git worktrees. Each ran
`just test --offline -p tze_hud_telemetry` with the specified job count.
Each checkout added the same test with a distinct frame count, exercised
the real collector and wrote the observed count to a private receipt.
The cold runs used new private targets. The warm runs edited that count in
each checkout before rebuilding. All 102 invocations passed 37 cases each,
with the expected receipt and zero skips or ignores.

Each cell gives **cold / warm**. Throughput is completed invocations per
minute over the whole batch. The p95 uses nearest rank, the slowest agent
in these small batches. Wait includes worker and target admission. RSS
is the sampled sum over the process trees and can count shared pages twice.

| Agents | Jobs each | p95 seconds | Runs/min | p95 wait seconds | Peak RSS MiB |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 2 | 5.30 / 0.93 | 11 / 65 | 0 / 0 | 565 / 327 |
| 4 | 2 | 8.10 / 2.12 | 30 / 113 | 0 / 0 | 2,252 / 1,562 |
| 12 | 1 | 22.59 / 6.04 | 32 / 119 | 0.001 / 0 | 4,347 / 2,863 |
| 12 | 2 | 24.13 / 4.37 | 30 / 165 | 17.55 / 3.13 | 5,390 / 3,799 |
| 12 | 10 (default) | 33.32 / 6.29 | 22 / 114 | 27.83 / 5.13 | 2,225 / 1,184 |

The cold targets added about 101 MiB each, or 1,208 MiB for twelve. The warm
edits reduced the total slightly. The rows above averaged 1.4–3.7 other busy
cores. These are sizing observations for a small CPU package. A full graphics
build has a much larger footprint. Compare like edits and host load before
changing the limits.

For a separate concurrency check, twelve processes each ran the same 28
`poc_acceptance::` cases serially from one prebuilt integration binary. All
336 executions passed in 10.96 seconds of wall time. This probes isolation
of the live loopback fixtures. The timing excludes compilation and discovery.
Run one copy with `just test --offline -p integration poc_acceptance::`.

To check file isolation, 52 tests across four prebuilt binaries shared a
temporary parent with a pre-existing file. Before cleanup, a single run
passed every test, overwrote that file and left 32 other entries. With
private directories, 12 workers each ran the same cases three times. All
1,872 executions passed, preserved the original file and left no entries.
The same 12-worker check on both switch tests passed 240 executions across
ten rounds. These runs test fixture isolation and exclude compilation.

A separate 12-case stress run found two portal tests appending diagnostics
to the same file on lock contention. With private logs, all 432 executions
across 12 workers and three rounds passed without leaving files behind.

The two Python reporting modules left 11 files after one run. Pre-existing
files with the old shared names caused two failures. With private paths,
12 concurrent copies passed all 408 checks and left the parent unchanged.
Run one copy with `just test --suite python-scripts-ci test_check_windows_perf_budgets test_report_telemetry_trend`.

## Full-suite checks

In two standalone workspace profiles on that host, the GPU group went from
1,226 to 313 cases. With four nextest threads, the earlier 2,723 cases took
113.7 seconds and the later 2,748 took 42.2 seconds. The separate integration
suite also serializes its 15 GPU cases. These were different revisions with
different background load. Both profiles used mold with debug info disabled.

A committed-tree gate with all three external dependency caches warm ran
3,749 tests across eight suites in 63.3 seconds, including 54.4 seconds for the
workspace and 54.6 seconds for the longest Python shard in parallel. The full
gate took 176.8 seconds, above the 60-second advisory target. It spent 12.1
seconds restoring dependencies and 98.9 seconds building tests alongside
the two Clippy runs. Scratch targets peaked around 7.3 GiB. Keep workspace
outputs private and measure build time separately when tuning this path.

A cold audit with `just gate --no-reuse` passed the same test count in
235.2 seconds overall, with 173.2 seconds for phase 1 and 59.2 seconds for
test execution. The two gate runs averaged 2.1 and 3.3 other busy cores
respectively. Neither reused a prior test result.

### Warm builds after a real edit

The gate builds workspace, integration and standalone calibration separately.
Workspace enables development features. The standalone command verifies that
calibration builds with its own features. Keeping workspace and integration
in one target also lets them share crates such as `tze_hud_scene`.

On a large enough worker the gate can start calibration when a lint build
releases three jobs. Look for `workspace copy verified` and `build-calibration`
in phase 1. The extra private copy contains verified external dependencies
only. Overlap needs a warm tests cache, at least three jobs per lint build,
at least eight test build jobs and 8 GiB of free scratch space after the
initial restores. If any are missing, the three builds run sequentially.
See the [gate rules](../engineering/tooling-spec.md) for details.

The table pairs measured runs on identical committed trees with the three
dependency profiles warm. Each row gives the sequential run first and the
overlapping run second. Build time includes the workspace and integration
commands and any sequential calibration. Overlapping calibration took
30–31 seconds inside that interval. Total time includes restores, checks
and all eight suites. Disk and RSS are sampled peaks in MiB.

| Tree | Cases | Build seconds | Total seconds | Scratch MiB | RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| `f7038a92b8d4` | 3,752 | 83.8 / 68.7 | 158.1 / 139.5 | 7,482 / 9,151 | 8,066 / 8,064 |
| `6b8f77db3275` | 3,758 | 78.8 / 70.8 | 146.8 / 139.5 | 7,459 / 9,157 | 8,471 / 8,950 |
| `64240be6e601` | 3,759 | 85.6 / 69.0 | 150.6 / 136.9 | 7,454 / 7,819 | 7,835 / 8,146 |

All runs used the same 20-CPU host with 1.5–1.8 other busy cores. Each pair
executed every case with zero skips and ignores. The last pair includes
early removal of completed lint targets. Restoring the extra copy took
2.9–4.5 seconds. On the middle tree, splitting workspace from integration
took 148.3 seconds overall and starting calibration immediately with fewer
workspace jobs took 147.4. Neither recovered the cost of starting early.

On the last overlapping run, sampled `tze_hud_runtime` compiler times were
33.0 seconds for workspace tests, 14.9 for the workspace library, 9.1 for
integration and 11.2 for calibration. The longest sampled individual link
was 1.5 seconds. These single runs show where to investigate further.
The complete warm gate still exceeds the 60-second advisory target.

### Aligning workspace and integration feature graphs

Profiling the sequential workspace-then-integration build in `target-tests/workspace`
showed three dev-only feature mismatches causing `-p integration --tests` to recompile
20 already-built crates (12 external crates plus 8 workspace libraries through
`tze_hud_runtime`, ~20.7s vs ~6.2s for `integration::it` alone):

1. `getrandom` (`std` enabled transitively by workspace `proptest` dev-deps, absent in
   `integration`): enabling `features = ["std"]` on workspace `getrandom` adds zero
   dependencies and unifies `getrandom`, `ahash` and `winit` across workspace,
   integration, calibration and Clippy.
2. `tze_hud_resource` (`test-support` enabled by workspace dev-deps, omitted in
   `tests/integration/Cargo.toml` `[dev-dependencies]`).
3. `tracing-core` (no-op `default = ["std", "valuable?/std"]` alias pulled in by
   `tracing-subscriber` in workspace and calibration, absent in `integration`, forcing
   recompiles of `tracing`, `h2`, `tower`, `axum`, `hyper`, `tonic` and 7 workspace
   libraries): pinning `tracing-subscriber` in `tests/integration/Cargo.toml`
   `[dev-dependencies]` (ignored in `[package.metadata.cargo-machete]`) aligns the hash
   while keeping `workspace`, `integration` and standalone `calibration` as separate
   feature-graph invocations and leaving shipped production graphs untouched.

Paired warm gate runs on the same 20-CPU host (baseline `1a0bd7ba` first, aligned
graph second; all three dep-caches warm, 0.000s CPU/GPU admission waits, 3,810 passed,
0 failed/skipped/ignored across all 8 suites):

| Warm edit | `build-tests` s | Phase 1 s | Total s | Scratch MiB | RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| `windowed/mod.rs` | 83.9 / 66.0 | 83.9 / 70.3 | 158.9 / 148.5 | 9,189 / 9,021 | 9,097 / 8,162 |
| `tze_hud_scene/src/lib.rs` | 86.5 / 69.6 | 86.5 / 75.3 | 165.4 / 152.1 | 9,241 / 9,028 | 7,727 / 7,725 |
| `operator/status.rs` | 86.7 / 68.4 | 86.7 / 73.1 | 163.8 / 147.4 | 9,241 / 9,004 | 8,377 / 9,359 |

Across the three pairs, `build-tests` dropped by 16.9–18.3 seconds (mean 17.7s,
-20.7%), total gate time dropped by 10.4–16.4 seconds (mean 13.4s), and peak scratch
dropped by 168–237 MiB (the `tests` dep-cache also shrank from 1.9 to 1.8 GiB). A cold
audit (`tools/gate --no-reuse`) passed all 3,810 cases in 225.2 seconds overall
(phase 1 `build-tests` 159.7s, phase 3 tests 63.1s, peak scratch 8,356 MiB, peak RSS
9,997 MiB, CPU wait 0.001s, GPU wait 0.000s).

Three other candidates were measured and rejected on the full critical path:

- **Starting all four Phase 1 builds concurrently with parallel dep-cache restores:**
  4-way contention slowed `build-tests` back to 70.1–75.2s, raised peak scratch to
  9,427–9,969 MiB and peak RSS to 8,750–9,574 MiB, and parallel restores regressed
  warm page-cache restores (7.1–8.4s vs 4.6–5.9s serial).
- **Raising `codegen-units` under `CARGO_INCREMENTAL=0`:** on `tze_hud_runtime` lib
  tests, `cgu=16` took 18.94s, `cgu=64` took 18.42s (-0.5s), and `cgu=256` regressed
  to 21.00s because most of the compile is single-threaded frontend work.
- **Extracting `event_loop_harness::tests` to an external `[[test]]` binary:** 69 of
  74 tests (11,982 of 12,153 lines) inspect private `WinitApp` methods and crate
  internals; moving them would require exposing dozens of private symbols.

With `build-tests` now at 66.0–69.6s, Phase 1 is bounded by the serialized
`cargo-clippy-windows-gnu` (33.1–37.3s) plus `build-calibration` (37.2–38.8s) chain
(70.3–75.3s).

Run `just test-affected --print-only` to check the plan after moving fixtures.
The planner includes explicit non-Cargo inputs. Keep its mappings and tests
together. The [full gate](../engineering/tooling-spec.md) remains the
landing authority. Keep the first failure and diagnose it before changing
the tree. A repeated run of an unchanged, previously successful tree can
reuse its pass immediately and tells you little about a real edit.
