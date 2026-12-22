# Test Suite Integrity & Anti-Bloat Rules

The test suite is shared, high-concurrency verification infrastructure run by [`tools/run-tests`](../../tools/run-tests) and enforced by [`tools/gate`](../../tools/gate).

## Zero Hidden Failures

- **No skips, ignores, xfails, quarantines, or retries:** Test execution runs with `retries = 0`. Adding `#[ignore]`, `pytest.mark.skip`, `pytest.mark.xfail`, `unittest.skip`, or nextest retry overrides is forbidden.
- **No unrecognized files under `tests/`:** Every file under `tests/` must belong to a recognized workspace test target or helper module; stray, renamed, disabled, or symlinked files fail the runner.
- **Complete execution reconciliation:**
  - Filtering that matches zero test files or zero test cases fails non-zero.
  - Every test file / suite must execute at least one test case and emit verified pass/fail/ignore evidence.
  - Full runs reconcile authoritative workspace test discovery (`cargo nextest list` + Python test discovery) against actual per-test execution records and fail if any compiled or source test was skipped, ignored, unexecuted, or duplicated.
  - `tools/gate` cross-checks `tools/run-tests` exit status against a single strict summary line (`<N> suite(s), 0 failed, ...`) and fails on disagreement, missing/duplicate summaries, or zero suites executed.
- **Tier discipline & real boundaries:** Keep unit (`crates/*/src`), component (`crates/*/tests`), and integration (`tests/integration`) tiers distinct. Prefer the highest tier that stays within budget. Do not mock internal workspace modules; test across real crate boundaries with real dependencies or declared deterministic/fault-injecting trait interfaces.

## Concurrency & Determinism

Tests must remain safe under hundreds of concurrent invocations on a shared host:

- **No global contention:** No fixed TCP/UDP ports (bind port `0`), no shared global temp paths, no shared queue names, and no writes outside each test's own ephemeral temp directory.
- **No wall-clock sleeps or polling:** Drive clocks, randomness, scheduling, retries, and I/O or crash faults through explicit deterministic interfaces (e.g., `TimeSource` in [`docs/invariants.md`](../invariants.md#9-time-is-injected)).
- **Order independence:** Running a filtered subset must produce the same pass/fail meaning as running the full suite.
- **Resource vs. input sharing:** Share expensive read-only runtime infrastructure (e.g., Mesa llvmpipe ICD, serialized GPU group) while isolating mutable state by unique per-test namespaces/directories. Never create broad shared input fixtures whose edit invalidates unrelated tests' cache keys.

## Deterministic Cost Checks vs. Advisory Wall-Clock Budgets

- **Never assert wall-clock time inside `tools/gate`:** Shared hosts under load turn wall-clock assertions into flakes. Enforce algorithmic and I/O performance invariants inside the gate via deterministic counted bounds (shaping counts, parse steps, durable syncs, allocations, token counts, spawned processes). Run timed latency/p99 benchmarks outside the gate in the scheduled depth lane (`just depth-lane --profile perf`, which sets `TZE_HUD_PERF_ASSERT=1`).
- **Linux-only gate OS boundary:** `tools/gate` runs authoritatively on Linux (including Mesa llvmpipe software GPU tests and `x86_64-pc-windows-gnu` cross-target Clippy on 3 crates when installed). Native Windows MSVC linking, native Windows boot/install smoke, Windows overlay gestures, and hardware GPU scanout stay outside the Linux fast gate and run on Windows hosts (see [`docs/development/windows.md`](../development/windows.md)).
- **Advisory wall-clock budgets:**
  - Targeted edit loop (`just test <filter>`): target a few seconds.
  - Full gate (`just gate`): target ~60 seconds warm; emit an advisory warning at 80% of budget on full runs to trigger curation—never fail the verdict for crossing the warning threshold.
  - **Per-suite hang timeout:** Enforce a hard per-suite timeout (default `5×` budget, configurable downward via `--timeout-secs`). Under `tools/gate`, callers may **lower** timeouts to stress-test, but attempts to **raise** limits above defaults are refused.

## Traceability & Structural Guards

Executed in Phase 2 of `tools/gate`:

1. **Requirement traceability (`tools/check-traceability`):** Mandatory requirements declared as `REQ-<DOMAIN>-<NNN>` in [`docs/invariants.md`](../invariants.md) and `docs/engineering/**` must carry explicit test citations (`# Spec: REQ-...` or `// Spec: REQ-...`), unless explicitly audited as `[DEFERRED: <reason>]` or `[UNBUILT: <reason>]`. Fails on uncited mandatory IDs, stale citations to unknown IDs, or malformed blocks.
2. **Dependency direction (`tools/check-layers`):** Enforces the crate layering DAG offline from `cargo metadata --locked --offline --no-deps`, rejecting accidental layer inversions (e.g., foundation crates `tze_hud_scene`, `tze_hud_telemetry`, `tze_hud_resource` depending on upper layers like `tze_hud_runtime`, `tze_hud_compositor`, `tze_hud_mcp`, `tze_hud_app`).
3. **Documentation integrity (`tools/check-docs`):** Verifies relative file links, Markdown heading anchors (`#anchor`), closed code fences, and opening `# ` H1 titles across tracked Markdown docs, alongside [`scripts/ci/check_current_references.py`](../../scripts/ci/check_current_references.py).

## Anti-Over-Testing & Curation

Every new test must catch a plausible bug no existing test catches and must be observed failing when the behavior it pins is removed or mutated. Redundant tests that add suite cost without unique fault detection are a review defect.

## Remediated Test Debt & Enforcement

The following pre-existing overrides have been eliminated and are now mechanically rejected by `tools/run-tests`:

- `.config/nextest.toml`: all `retries = 2` overrides removed (`retries = 0` enforced mechanically).
- `crates/tze_hud_runtime/src/question_placement.rs`: `#[ignore]` removed (moved to opt-in `windows-desktop-probe` feature); `#[ignore]` is mechanically rejected across all Rust sources.
- `crates/tze_hud_input/src/{scroll,command,lib}.rs` and `crates/tze_hud_compositor/src/markdown.rs`: deterministic functional/output-bound assertions run unconditionally; wall-clock timing checks are gated behind `TZE_HUD_PERF_ASSERT=1` in the depth lane.
