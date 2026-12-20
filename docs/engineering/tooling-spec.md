# Tooling Specification

Executable contract for `tze-hud`'s local gate, landing, watcher, caching, staging, compatibility, and release tooling.

## 1. Host Tools Manifest (`tools/host-tools.json`)

Every permitted host executable is declared in [`tools/host-tools.json`](../../tools/host-tools.json) as `required` or `optional`, with its version-probe arguments and (when pinned) required version regex.

- `tools/gate` resolves each declared binary directly to its real executable path (dereferencing rustup shims to the active pinned toolchain binaries under `rustup which` / toolchain `bin/`), hashes its file bytes plus version-probe output, and constructs an ephemeral symlink-only `PATH` exposing **only** declared tools.
- Required tools (Linux gate): `git`, `cargo`, `rustc`, `rustfmt`, `cargo-clippy`, `clippy-driver`, `cargo-nextest` (`0.9.114`), `cargo-machete` (`0.9.2`), `cargo-deny` (`0.20.2`), `mold`, `python3`, `shellcheck`, `flock`, `cc`, `ld`, `ar`, `env`, `sh`, `bash`, `cmp`, `cp`, `rm`, `mkdir`, `mktemp`, `grep`, `sed`, `awk`, `find`, `sort`, `xargs`, `sha256sum`, `tr`, `head`, `tail`, `wc`, `cat`, `chmod`, `ln`, `dirname`, `basename`, `uname`, `nproc`, `df`, `timeout`.
- Optional tools: `just`, `x86_64-w64-mingw32-gcc`.
- Missing required tools or mismatched toolchain/component versions fail closed immediately without downloading or auto-installing anything.

## 2. Offline Dependency Stores

Because `tools/gate` strips caller environment variables and sets `HOME` to an empty ephemeral directory, offline dependencies come from explicit, read-only host-local stores:

- **Cargo offline store (`CARGO_HOME` source):** Auto-discovered from `TZE_OFFLINE_CARGO_HOME` or the host's prepared `~/.cargo` (captured **before** env stripping) and bound read-only into the gate via a generated `--config` pointing `source.crates-io.replace-with` or read-only `CARGO_HOME` mirror. Cargo runs strictly with `--locked --offline`. Missing crates or corrupt caches fail closed with exit code `2` (host prerequisite error) without mutating the source store.
- **Python offline environment:** Auto-discovered from `TZE_OFFLINE_PYTHON` or the repository's `.venv/bin/python3` (if present) / system `python3`; verified to import `pytest`, `grpc`, `google.protobuf`, `PIL`, and `blake3` offline before running tests. Missing packages fail closed with exit code `2`.
- **Vulkan software ICD:** Verified to exist at `/usr/share/vulkan/icd.d/lvp_icd.x86_64.json` or `/usr/share/vulkan/icd.d/lvp_icd.json`; missing ICD fails closed with exit code `2`.

## 3. Hermetic Committed-Tree Gate (`tools/gate`)

CLI: `tools/gate [--no-dep-cache] [--no-reuse] [--timeout-secs N] [COMMIT]`

1. **Clean committed tree only:**
   - Default `COMMIT` is `HEAD`.
   - When gating the current working tree's `HEAD` (no explicit non-HEAD commit or unless `--allow-dirty-checkout` is **never** offered), refuse if `git status --porcelain=v1 -z --untracked-files=all` is non-empty (dirty worktrees are always refused).
   - Refuse any commit tree containing git submodules (mode `160000` in `git ls-tree -r`).
   - Export `<COMMIT>` into an ephemeral clean directory using `git archive --format=tar <COMMIT>` piped to `tar -xf -` with `GIT_NO_REPLACE_OBJECTS=1` and empty git config/attributes, leaving the caller's worktree and index untouched.
2. **Tree-level pass reuse (unless `--no-reuse`):**
   - Cache root: `<git-common-dir>/tze-cache/` (never overridable by caller env vars).
   - If `gate-pass/<tree-hash>` exists and matches the current host-tool digest, report instant reuse and exit `0`.
3. **Clean deterministic offline environment:**
   - Strip caller environment variables, set `HOME` to a fresh empty temp dir, unset `CDPATH`, `RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, `CARGO_TARGET_*`, `NEXTEST_*`, `SKIP_GPU_TESTS`, `TZE_HUD_SKIP_GPU_TESTS`, `TZE_HUD_PERF_ASSERT`, `TZE_HUD_TEST_BUDGET_SLACK`, `PIP_*`, `PYTHON*`.
   - Use curated symlink-only `PATH` from `tools/host-tools.json`.
   - Enforce `rust-toolchain.toml` exact channel (`1.88`) and components (`rustfmt`, `clippy`).
4. **Phased parallel execution & shared-host CPU budgeting:**
   - Partition `CARGO_BUILD_JOBS` from the process CPU affinity mask (fallback to host CPU count): test builds get `max(1, N // 2)`, lint/clippy gets `max(1, N // 4)`, using separate `CARGO_TARGET_DIR` directories so concurrent Cargo processes never serialize on target locks.
   - **Phase 1 (parallel):**
     - `shellcheck` on all tracked executable shell scripts (`tools/`, `scripts/`, `.githooks/`).
     - `cargo fmt --all --check`.
     - `cargo clippy --locked --offline --workspace --all-targets --features benchmark/headless -- -D warnings` (plus `windows-gnu` cross-target clippy on `tze_hud_runtime`, `tze_hud_compositor`, `tze_hud_config` when the target is installed).
     - Test-binary pre-compilation using `cargo nextest list --locked --offline --list-type binaries-only` for the workspace (including headless benchmark and calibration tests) and integration. Store the binary manifests and locked Cargo metadata in the private test target for phase 3. Build the calibration executable there too.
     - Python syntax check (`py_compile`) across `tools/` and `scripts/`.
   - **Phase 2 (parallel, gated on Phase 1):**
     - Existing guards: `scripts/ci/check_untracked_evidence.sh`, `scripts/ci/check_host_identifiers.py`, `scripts/ci/check_current_references.py`, `scripts/ci/check_dev_mode_defaults.py`, `cargo machete`, `cargo deny --offline check licenses bans sources`.
     - New guards: `tools/check-layers` (crate DAG from offline `cargo metadata`), `tools/check-docs` (links, anchors, closed fences, H1 titles), `tools/check-traceability` (`REQ-...` spec citations).
     - Slice 4 additions: compatibility baseline replay and synthetic staging verification.
   - **Phase 3 (gated on Phase 1 & 2):**
     - Run `tools/run-tests --gate --no-build` reusing Phase-1 compiled test binaries.
     - Cross-check exit code `0` against exactly one strict summary line matching `^RUN_TESTS_SUMMARY: (\d+) suite\(s\), 0 failed, (\d+) passed, 0 skipped, 0 ignored$` with suites `>= 1` and passed `>= 1`.
5. **Pass marker recording:**
   - Write `<git-common-dir>/tze-cache/gate-pass/<tree-hash>` atomically (temp file + rename) **only** after all phases and summary cross-checks succeed. Never write on failure.

## 4. Test Runner (`tools/run-tests`)

Use `just test [--jobs N] [--package NAME] [--suite NAME] [FILTER...]` for edits.
See [parallel agent testing](../development/parallel-tests.md) for target selection and worker sizing.
The gate invokes `tools/run-tests --gate --no-build` with a private phase-1 target.
It refuses package, suite, language and case filters. The runner passes both Cargo
and binary metadata to nextest for discovery and execution, then matches every
successful JSON event against the selected package, binary and case. Only explicit
filter exclusions may account for nextest's skipped count during local runs.

- Enforces zero unrecognized/disabled/symlinked files under `tests/`.
- Runs Rust workspace tests (`cargo nextest` with `VK_ICD_FILENAMES` pinned to llvmpipe, `HEADLESS_FORCE_SOFTWARE=1`, `TZE_HUD_REQUIRE_GPU=1`), `tests/integration`, `token_footprint_calibration` determinism check, and Python suites (pytest for user-test and scripts/tests, unittest discovery for scripts/ci, tools/tests, user-test-performance scripts and any top-level Python tests). The user-test workers compare ordered collections and execute disjoint slices. Each slice reconciles passed IDs and rejects skips and expected failures, including subtest failures.
- Under `--gate`: refuses `--timeout-secs` above default (`300s` per suite), reconciles discovered tests against executed tests, prints advisory warning when wall-clock time exceeds 80% of budget (`60s` default), and emits exactly one `RUN_TESTS_SUMMARY:` line.
- With `[FILTER...]`: fails non-zero if no suite or test case matches the filter.

## 5. Independent Post-Landing Watcher (`tools/watch-main`)

CLI: `tools/watch-main --remote <url-or-path> --state-dir <dir> [--min-free-mb N]`

- Maintains an independent, unshared clone under `<state-dir>/repo` with zero shared caches.
- Tracks the last verified `origin/main` commit in a private ref `refs/tze-watch/last-seen`.
- Checks host prerequisites first (free disk space, required tools, offline Cargo/Python stores, llvmpipe ICD); on host/prerequisite failure exits **`2`** without emitting a regression report and leaves the new head pending retry.
- Verifies strict ancestry (`git merge-base --is-ancestor <last-seen> <new-head>`); history rewrites or force-pushes are classified as repository regressions (exit **`1`**).
- Runs the new head's own `tools/gate <new-head> --no-reuse` completely cold, writing immutable per-run logs and a structured JSON report under `<state-dir>/runs/<timestamp>-<sha>/`. Exits `0` on pass, `1` on regression, `2` on host prerequisite failure.

## 6. Fast Affected Loop, 3-Layer Cache, Staging, Compatibility & Offline Packaging

- **Affected tests (`tools/affected-tests` / `just test-affected [BASE]`):** Computes impacted workspace crates strictly from offline `cargo metadata` reverse-dependency closure plus a NUL-delimited base-to-worktree diff and untracked paths. Moves include both paths. Explicit cross-package test inputs supplement Cargo edges. An invalid base fails. The planner falls back to the whole workspace on root config, lockfile, toolchain, nextest, assets, or tooling changes.
- **3-Layer Clone-Local Reuse (`tools/_cache.py` under `<git-common-dir>/tze-cache/`):**
  1. `gate-pass/<tree-hash>`: tree-level pass reuse; invalidated on failure or `FLAKY`.
  2. `dep-cache/<key>`: allowlist-sanitized external third-party dependencies only (zero workspace artifacts), non-blocking `flock` (`LOCK_SH|LOCK_NB` hit, `LOCK_EX|LOCK_NB` publish, cold fallback if busy, never unlinking `.lock` files, bounded LRU eviction, self-healing on corruption). Bypassable with `--no-dep-cache` or `--no-reuse`.
  3. `test-reuse/<key>`: keyed on committed `(path, mode, content)`, harness files, `host-tools.json` digest, limits, and fixed env. Supports `# test-reuse: whole-tree` and `# test-reuse: inputs ...` with **mandatory physical isolation** (isolated directory view containing only keyed inputs so undeclared file reads fail with `ENOENT`), monotone staged subset builds (`StagedSubsetBuilder`), atomic `LOCK_EX` sticky `.fail` recording and loud `FLAKY` pass-after-fail abort (even under `--no-reuse`), separating host-prerequisite exit `2` before sticky failure recording.
- **Modular local staging (`tools/stage` + `staging/synthetic-scenario.json`):** Supports `create`, `swap` (major-version compatibility verified at startup), `reset` (immutable snapshot SHA-256 verification, downward-only tier flow `prod -> uat -> dev`, new `lineage_id`), and scenario verbs `open`/`check`/`record`/`gate` replayed in Phase 2 of `tools/gate`.
- **Semantic compatibility baselines (`compatibility/v0.1.0/` + `tools/check-compatibility`):** Single numeric `vMAJOR.MINOR.PATCH` workspace version with immutable SHA-256-pinned fixtures replayed in Phase 2 of `tools/gate` without re-serialization.
- **Offline reproducible packaging (`tools/release-build` + `tools/verify-release`):** Exports strictly from committed `HEAD` (refusing dirty worktrees), builds offline with `--locked --offline` and `--remap-path-prefix` (zero leaked host paths), writes deterministic `.tar.gz`, `deployment-manifest.json`, `evidence-pack.json`, and writes `release.json` **last** (discarding incomplete builds on error). Verified by the independent non-executing `tools/verify-release` inspector.

## Executable Requirements

Every mandatory requirement below must be cited by at least one automated test (`# Spec: REQ-...` or `// Spec: REQ-...`):

- `REQ-GATE-001`: `tools/gate` refuses dirty working trees and repositories containing git submodules, and exports only committed git objects without mutating the caller's worktree.
- `REQ-GATE-002`: `tools/gate` strips caller environment variables, replaces `HOME` with an empty ephemeral directory, and executes under a curated symlink-only `PATH` built from `tools/host-tools.json`.
- `REQ-GATE-003`: `tools/gate` cross-checks `tools/run-tests` exit status against exactly one strict summary line (`RUN_TESTS_SUMMARY:`) and records `gate-pass/<tree-hash>` only on full pass (never on failure).
- `REQ-LAND-001`: `tools/land` refuses `main`, detached `HEAD`, dirty/untracked worktrees, and missing or malformed `Review:` trailers (including `Review: none` on high-risk tooling paths or test deletions/renames).
- `REQ-LAND-002`: `tools/land` requires `Scope-Review:` when adding requirement IDs and `Removes-Requirements:` naming every removed requirement ID, re-checked after rebasing onto `origin/main`.
- `REQ-LAND-003`: `tools/land` serializes landings via clone-common-dir `flock` (closed in child processes), fetches `origin/main` into a private ref without overwriting `FETCH_HEAD`, rebases and squashes multi-commit branches before gating, and extracts `tools/gate` from the fixed squashed commit object.
- `REQ-LAND-004`: `tools/land` requires both exit `0` and a matching `gate-pass/<tree-hash>` marker before fast-forward pushing, retries on concurrent `main` advance, fails immediately when push is rejected without `main` moving, and preserves mid-gate local commits with a `git rebase --onto` hint.
- `REQ-TEST-001`: `tools/run-tests` rejects unrecognized, disabled, or symlinked files under `tests/`, empty filter matches, nextest retries `> 0`, Rust `#[ignore]`, and attempts to raise timeouts above default under `--gate`.
- `REQ-TEST-002`: `tools/check-layers`, `tools/check-docs`, and `tools/check-traceability` enforce offline crate DAG direction, Markdown link/anchor/fence/title integrity, and requirement-ID citation coverage.
- `REQ-WATCH-001`: `tools/watch-main` detects non-fast-forward `origin/main` history rewrites as exit `1` repository regressions, distinguishes host prerequisite failures as exit `2`, and runs the new head's own `tools/gate <head> --no-reuse`.
- `REQ-CACHE-001`: `tools/affected-tests` derives reverse-dependency closures strictly from offline `cargo metadata` with whole-workspace fallback on root/shared changes, and `dep-cache` stores allowlist-sanitized external deps only under non-blocking `flock` without unlinking lockfiles.
- `REQ-CACHE-002`: `test-reuse` enforces physical isolation for narrowed `# test-reuse: inputs ...` checks, monotone staged subset builds, sticky `.fail` recording, and loud `FLAKY` abort on pass-after-fail (including under `--no-reuse`).
- `REQ-STAGE-001`: `tools/stage` supports isolated `create`, compatibility-verified `swap`, downward-only immutable-snapshot `reset` with new `lineage_id`, and one-file synthetic scenario replay (`gate`).
- `REQ-COMPAT-001`: `tools/check-compatibility` verifies immutable SHA-256 baselines under `compatibility/vMAJOR.MINOR.0/` and replays their config, agent, theme, and MCP wire schemas.
- `REQ-REL-001`: `tools/release-build` builds offline from committed `HEAD` with deterministic tarballs, path remapping, evidence pack, and `release.json` written last; `tools/verify-release` inspects all digests and host-path leak absence without executing outputs.

## GitHub Ruleset Cutover

To enable direct fast-forward pushes from `tools/land` on `tzeusy-org/tze-hud`, update repository ruleset **`main merge queue`** (ID `24321785`) in GitHub Settings → Rules → Rulesets:

- **Keep:** `Restrict deletions` (`deletion`) and `Block force pushes` (`non_fast_forward`).
- **Remove:** `Require a pull request before merging` (`pull_request`), `Require merge queue` (`merge_queue`), and `Require status checks to pass` (`required_status_checks`).

Until this ruleset is updated, `tools/land` will complete gating locally and surface GitHub's ruleset rejection at the fast-forward push step (step 6).
