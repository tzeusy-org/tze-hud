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

**OS boundary:** `tools/gate` is authoritative on **Linux** (plus `x86_64-pc-windows-gnu` cross-target Clippy on `tze_hud_runtime`, `tze_hud_compositor`, and `tze_hud_config` when the rustup target is installed). Native Windows MSVC linking, Windows boot/install smoke, Windows overlay/WARP gestures, and hardware GPU scanout remain outside the Linux fast gate and run separately on Windows hosts (see [`docs/development/windows.md`](../development/windows.md)).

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
   - On Linux, [capacity admission](../../tools/_common.py) permits one full Cargo gate per home directory. Check the exact tree pass before queueing and again on admission. The landing lock remains separate and clone-local. Admission lives in the shared helper already extracted by older landing and watcher scripts.
   - For N eligible CPUs, phase 1 requests `max(1, 3 * N // 4)` worker slots. Each Clippy build gets one quarter of the grant, rounded down with a minimum of one. Tests get the remainder with a minimum of one. Limit simultaneous commands to the grant and six at most. Phase 2 requests up to six slots. Phase 3 requests `max(default_jobs(), min(16, max(1, 3 * N // 4)))` slots and reserves the GPU for the full test pass.
   - Build with `CARGO_INCREMENTAL=0` in separate disposable targets under `~/.cache/tze-hud/builds/` to avoid filling memory-backed temporary storage. Reserve each Cargo build's full job count until it finishes. Remove successful lint targets immediately unless they still need to publish dependencies. Remove those after publication. The source export and test home remain private.
   - **Phase 1 (parallel):**
     - `shellcheck` on all tracked executable shell scripts (`tools/`, `scripts/`, `.githooks/`).
     - `cargo fmt --all --check`.
     - `cargo clippy --locked --offline --workspace --all-targets --features benchmark/headless -- -D warnings` (plus `windows-gnu` cross-target clippy on `tze_hud_runtime`, `tze_hud_compositor`, `tze_hud_config` when the target is installed).
     - Test-binary pre-compilation using `cargo nextest list --locked --offline --list-type binaries-only` for the workspace (including headless benchmark and calibration tests) and integration. Keep workspace, integration and standalone calibration feature sets separate so one package's development dependencies cannot hide a missing feature in another build. Store the binary manifests, locked Cargo metadata and calibration executable in the private test target for phase 3.
     - Normally one Cargo writer builds all three in sequence. With integration and benchmark present, a verified tests cache hit, at least three jobs per lint build, eight test build jobs and 8 GiB of free scratch space after restores, try a second verified restore. On success, build workspace then integration in the private `target-tests/workspace` copy. Their nextest manifests contain absolute executable paths. Start standalone calibration in `target-tests` when three compiler slots become available. A failed extra restore or unavailable space estimate leaves the single writer plan intact.
     - Python syntax check (`py_compile`) across `tools/` and `scripts/`.
   - **Phase 2 (parallel, gated on Phase 1):**
     - Existing guards: `scripts/ci/check_untracked_evidence.sh`, `scripts/ci/check_host_identifiers.py`, `scripts/ci/check_current_references.py`, `scripts/ci/check_dev_mode_defaults.py`, `cargo machete`, `cargo deny --offline check licenses bans sources`.
     - Structural guards: `tools/check-layers` (crate DAG from offline `cargo metadata`), `tools/check-docs` (links, anchors, closed fences, H1 titles), `tools/check-traceability` (`REQ-...` spec citations), `tools/check-compatibility` (immutable baseline replay), and `tools/stage gate` (synthetic staging verification).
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

An editable run also builds a fresh manifest per selected Rust suite. Discovery,
GPU selection and execution use those same binaries. The runner evaluates the
configured GPU filter with nextest for narrow selections. An unfiltered workspace
run always takes the GPU lease. Test and dev-mode builds of the compositor check
the assigned group before constructing a headless device under nextest. Use
`cargo nextest show-config test-groups` for both workspace and integration after
changing [the filter](../../.config/nextest.toml).

Cargo metadata, compilation, discovery and execution share the suite timeout.
The calibration pair and its baseline check also share one deadline. Admission
waits are reported separately on stderr and excluded from the deadlines. On
POSIX, the runner stops a timed-out command's process group, including Cargo
launched by the source guard.

- Enforces zero unrecognized/disabled/symlinked files under `tests/`.
- Runs Rust workspace tests (`cargo nextest` with `VK_ICD_FILENAMES` pinned to llvmpipe, `HEADLESS_FORCE_SOFTWARE=1`, `TZE_HUD_REQUIRE_GPU=1`), `tests/integration`, `token_footprint_calibration` determinism check, and Python suites (pytest for user-test and scripts/tests, unittest discovery for scripts/ci, tools/tests, user-test-performance scripts and any top-level Python tests). Sharded pytest and unittest workers (`python-user-test`, `python-scripts-tests`, `python-tools`) compare ordered collections and execute disjoint slices (`TestCase`-grouped for unittest so `setUpClass` runs once per class). Each slice reconciles passed IDs and rejects skips and expected failures, including subtest failures.
- Under `--gate`: refuses `--timeout-secs` above default (`300s` per suite), reconciles discovered tests against executed tests, prints advisory warning when wall-clock time exceeds 80% of budget (`60s` default), and emits exactly one `RUN_TESTS_SUMMARY:` line.
- With `[FILTER...]`: fails non-zero if no suite or test case matches the filter.

## 5. Independent Post-Landing Watcher (`tools/watch-main`)

CLI: `tools/watch-main --remote <url-or-path> --state-dir <dir> [--branch main] [--min-free-mb N] [--file-bead] [--beads-repo <path>]`

Scheduler helpers: `tools/watch-main --print-schedule {systemd,cron} [...]` and `tools/watch-main --install-schedule {systemd,cron} [--schedule-dir <dir>] [--interval-minutes N] [--unit-name NAME] [--apply]`

- Maintains an independent, unshared clone under `<state-dir>/repo` with zero shared caches.
- Tracks the last verified `origin/main` commit in a private ref `refs/tze-watch/last-seen`.
- Checks host prerequisites first (free disk space, `git`, `--beads-repo` directory and `bd` when `--file-bead` is set, plus `tools/gate`'s required tools, offline stores, and llvmpipe ICD); on host/prerequisite failure exits **`2`** without emitting a regression report and leaves the new head pending retry.
- Verifies strict ancestry (`git merge-base --is-ancestor <last-seen> <new-head>`); history rewrites or force-pushes are classified as repository regressions (exit **`1`**).
- Runs the new head's own `tools/gate <new-head> --no-reuse` completely cold, writing immutable read-only per-run logs (`gate.log`) and a structured JSON report (`report.json`) under `<state-dir>/runs/<timestamp>-<sha>/`. Exits `0` on pass, `1` on regression, `2` on host prerequisite failure.
- When `--file-bead` is enabled, files a P0 bug bead once per regressed commit across all regression kinds (`history_rewrite`, `missing_gate`, `gate_failure`), targeting `--beads-repo <path>` via `bd -C <path> create ...` so cold watchers running from isolated clones write to the authoritative Beads tracker.
- Portable scheduler templates live under [`tools/templates/`](../../tools/templates/tze-hud-watch-main.service) (`.service`, `.timer`, `.cron`). `--install-schedule` is dry-run by default and only writes rendered files when `--apply` is passed; it never reloads `systemd` or edits the live user crontab automatically.

## 6. Scheduled Depth Lane (`tools/depth-lane` / `just depth-lane`)

CLI: `tools/depth-lane [--profile quick|advisories|fuzz|perf|gpu|gestures|benchmark|mutation|full] [--step NAME ...] [--list] [--dry-run] [--seed HEX] [--date YYYY-MM-DD] [--proptest-cases N] [--timeout-secs N] [--output-dir DIR] [--json-report FILE] [--fail-fast] [--file-bead] [--beads-repo PATH]`

Scheduler helpers: `tools/depth-lane --print-schedule {systemd,cron} [...]` and `tools/depth-lane --install-schedule {systemd,cron} [--schedule-dir <dir>] [--unit-name NAME] [--on-calendar EXPR] [--cron-schedule EXPR] [--apply]`

- Orchestrates heavier non-blocking verification outside `tools/gate`:
  - **Online RustSec advisories (`advisories`):** runs `cargo deny --locked --format json check advisories` online against `deny.toml` waivers (strictly outside offline `tools/gate` and without hosted advisory workflows, without mutating `Cargo.lock`), classifying clean summaries as `0`, unwaived advisory or config/unexpected failures fail-closed as `1` (extracting unwaived `RUSTSEC-...` IDs), and network/DB-fetch or missing-tool errors as `2` (`prereq_error`).
  - **Rotating property/fuzz campaigns (`fuzz` / `quick`):** derives a deterministic daily UTC seed (or caller-supplied `--seed` / `--date`), passes `TZE_HUD_DEPTH_SEED`, `PROPTEST_RNG_SEED` (base-10 `u64`), `PROPTEST_CASES`, and `PROPTEST_DISABLE_FAILURE_PERSISTENCE=1` (preventing tracked `.proptest-regressions` writes).
  - **Timed latency/p99 assertions (`perf` / `quick`):** runs release-mode unit, compositor `vector_and_replay`, `vertical_slice` `budget_assertions`, and `integration` (`text_stream_portal_cadence` + `poc_acceptance`) checks with `TZE_HUD_PERF_ASSERT=1` plus `scripts/ci/run_constrained_envelope.sh`.
  - **Strict llvmpipe GPU (`gpu`), Linux tier-L gestures (`gestures`), constrained-envelope (`benchmark`), and non-in-place `cargo-mutants` (`mutation`).**
- Isolates Cargo-compiling steps under a private default `CARGO_TARGET_DIR` (`~/.cache/tze-hud/builds/depth-lane` when unset) and coordinates target, worker, and GPU leases via [`tools/_common.py`](../../tools/_common.py) admission in `target -> workers -> GPU` order (forwarding held lock FDs via `pass_fds` and clamping worker/llvmpipe thread caps) so scheduled runs never contend with `tools/gate`, `tools/watch-main`, or main checkout builds.
- Enforces per-step process-group timeouts, always writes persistent readable per-step logs (`<step>.log`, `0644`) and an immutable `report.json` (`0444`) on non-dry-run executions under `--output-dir` (default ignored `test_results/depth-lane/<stamp>-<seed>-<pid>/`, zero tracked-file pollution), optionally files deduplicated bug beads on failure/timeout via `--file-bead` / `--beads-repo` (P1 for advisories, P2 for other steps; never on exit `2` `prereq_error` or `--dry-run`), and preserves exit codes `0` (pass / dry-run / list), `1` (step failure or timeout), and `2` (missing host prerequisite or invalid invocation).
- Portable scheduler templates live under [`tools/templates/`](../../tools/templates/tze-hud-depth-lane.service) (`.service`, `.timer`, `.cron`). `--install-schedule` is dry-run by default, forwards `--file-bead` and `--beads-repo`, only writes rendered files when `--apply` is passed, rejects fixed `--seed`/`--date` on recurring schedules, and never reloads `systemd` or edits the live user crontab automatically.

## 7. Fast Affected Loop, 3-Layer Cache, Staging, Compatibility & Offline Packaging

- **Affected tests (`tools/affected-tests` / `just test-affected [BASE]`):** Computes impacted workspace crates strictly from offline `cargo metadata` reverse-dependency closure plus a NUL-delimited base-to-worktree diff and untracked paths. Moves include both paths. Explicit cross-package test inputs supplement Cargo edges. An invalid base fails. The planner falls back to the whole workspace on root config, lockfile, toolchain, nextest, assets, or tooling changes.
- **3-Layer Clone-Local Reuse (`tools/_cache.py` under `<git-common-dir>/tze-cache/`):**
  1. `gate-pass/<tree-hash>`: tree-level pass reuse; invalidated on failure or `FLAKY`.
  2. `dep-cache/<key>` holds external dependency artifacts for three separate profiles (native Clippy, tests and Windows GNU Clippy when installed). Windows checks need both host tools and target artifacts. Cargo metadata supplies the allowlist and excludes all workspace and local path crates. Each restore verifies the names, modes and contents of a private copy against a SHA-256 manifest before installing it into an empty build. Corrupt entries fall back to a cold build. Readers take a nonblocking shared `flock`, writers take a nonblocking exclusive lock, and bounded LRU eviction preserves the lock files.
     - Cargo fingerprints registry source paths. During compilation, an exclusive nonblocking lock leases one clone-local `build-cargo-home` symlink to the gate's temporary Cargo home. Only the path stays stable between builds. The gate releases the alias before running guards or tests, which use the private home directly. All workspace targets remain private.
     - A busy alias, `--no-dep-cache` or `--no-reuse` bypasses dependency reads and writes. A logged hit confirms a verified restore. Cargo still decides artifact freshness, exercised by a [real offline build test](../../tools/tests/test_cache_and_affected.py).
  3. `test-reuse/<key>`: keyed on committed `(path, mode, content)`, harness files, `host-tools.json` digest, limits, and fixed env. Supports `# test-reuse: whole-tree` and `# test-reuse: inputs ...` with **mandatory physical isolation** (isolated directory view containing only keyed inputs so undeclared file reads fail with `ENOENT`), monotone staged subset builds (`StagedSubsetBuilder`), atomic `LOCK_EX` sticky `.fail` recording and loud `FLAKY` pass-after-fail abort (even under `--no-reuse`), separating host-prerequisite exit `2` before sticky failure recording.
- **Modular local staging (`tools/stage` + `staging/synthetic-scenario.json`):** Supports `create`, `swap` (major-version compatibility verified at startup), `reset` (immutable snapshot SHA-256 verification, downward-only tier flow `prod -> uat -> dev`, new `lineage_id`), and scenario verbs `open`/`check`/`record`/`gate` replayed in Phase 2 of `tools/gate`.
- **Semantic compatibility baselines (`compatibility/v0.1.0/` + `tools/check-compatibility`):** Single numeric `vMAJOR.MINOR.PATCH` workspace version with immutable SHA-256-pinned fixtures replayed in Phase 2 of `tools/gate` without re-serialization.
- **Offline reproducible packaging (`tools/release-build` + `tools/verify-release`) vs signed public Windows releases ([`.github/workflows/release-windows.yml`](../../.github/workflows/release-windows.yml)):** `tools/release-build` (`REQ-REL-001`) exports strictly from committed `HEAD` (refusing dirty worktrees), builds offline with `--locked --offline` and `--remap-path-prefix` (zero leaked host paths), writes deterministic `.tar.gz`, `deployment-manifest.json`, `evidence-pack.json`, and writes `release.json` **last** (discarding incomplete builds on error), verified by the independent non-executing `tools/verify-release` inspector. Signed public Windows MSVC releases are kept separate in the on-demand `release-windows.yml` workflow (`v*` tags or manual `workflow_dispatch` on `main`/`v*` only): it compiles native `--release` (fat LTO, static CRT), verifies `--version` and PE icon/`PerMonitorV2` resources, runs Windows-only `windows_smoke.py` and `windows_install_smoke.py`, and signs and publishes `tze_hud.exe`, `.minisig`, `.sha256`, and `.pdb` from an isolated `ubuntu-latest` job gated by the owner-approved `windows-release` GitHub Environment (sole holder of `MINISIGN_SECRET_KEY`).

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

Completed on `tzeusy-org/tze-hud` for repository ruleset **`main merge queue`** (ID `24321785`) in GitHub Settings → Rules → Rulesets:

- **Preserved:** `Restrict deletions` (`deletion`) and `Block force pushes` (`non_fast_forward`).
- **Removed:** `Require a pull request before merging` (`pull_request`), `Require merge queue` (`merge_queue`), and `Require status checks to pass` (`required_status_checks`).

`tools/land` fast-forward pushes directly to `main` under these rules while server-side protection continues to block branch deletion and force pushes.
