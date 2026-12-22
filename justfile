# tze_hud dev harness — local gate, landing, test, and depth-lane recipes.
#
# Prerequisite: just (https://github.com/casey/just); protoc is fetched by Cargo.
#
# Usage:
#   just                  # run the default check
#   just gate [args...]   # authoritative hermetic offline gate (tools/gate)
#   just land [args...]   # sole direct-landing route to main (tools/land)
#   just watch-main ...   # independent cold post-landing verifier (tools/watch-main)
#   just depth-lane ...   # scheduled depth-lane campaigns outside the gate (tools/depth-lane)
#   just fmt              # format check
#   just clippy           # lint check
#   just pre-push         # ref-aware fmt + workspace all-target Clippy
#   just test [-j N] [-p PACKAGE] [--suite NAME] [filter...]  # local test runner
#   just test-affected [BASE] [--print-only] [--jobs N]       # inspect or run affected tests
#   just test-gpu         # GPU subset only (compositor + pixel_readback), llvmpipe-pinned, with timeouts
#   just test-integration # integration headless suites
#   just test-python      # pure-Python suites (pytest + scripts/ci + tools/tests)
#   just check-layers     # offline workspace crate layering guard
#   just check-docs       # Markdown links, anchors, fences, and titles guard
#   just check-traceability # requirement ID (# Spec: REQ-...) traceability guard
#   just token-footprint    # deterministic LLM-facing token-footprint gate
#   just production-boot    # vertical_slice production config boot
#   just canonical-app-boot # canonical app production config boot
#   just deps-unused        # cargo machete: unused dependencies (enforced by tools/gate)
#   just dead-code <crate>  # advisory list of dead pub items in one crate
#   just dev-mode-guard     # verify dev-mode is not enabled in any package's default build
#   just idle-efficiency-checker # fail-closed idle artifact contract tests
#   just clippy-windows-gnu # clippy on the windows-gnu target (skips if Rust target missing)
#   just cargo-deny         # advisories/licenses/bans/sources (skips if cargo-deny missing)
#   just bootstrap # install/report dev-host deps (scripts/dev-bootstrap.sh; --check to report only)
#   just build-windows # cross-build tze_hud.exe for x86_64-pc-windows-gnu
#   just gesture [scenario...] # tier-L gesture checks: fresh Linux build, private Xvfb, XTEST input (local only)
#   just ci        # full local recipe sweep (use `just gate` for the authoritative offline gate)
#
# GPU tests (compositor render tests + runtime pixel_readback) already run inside
# `just test` and `just gate` (the explicit feature enables tze_hud_runtime/dev-mode,
# so pixel_readback is built and run). `just test-gpu` runs just that GPU subset and
# fails if the llvmpipe ICD is missing (the strict GPU lane).
#
# Every recipe that builds a GPU device pins the Vulkan loader to Mesa llvmpipe
# when its ICD is installed: with a hardware ICD (e.g. NVIDIA) next to it,
# concurrent device construction can wedge the driver. Do not run bare
# `cargo test -p tze_hud_compositor` on a host with a hardware GPU ICD.
#
# Protocol builds select bundled protoc 31.1 (=3.2.0) for the build host, ignoring PROTOC.

# Mesa llvmpipe Vulkan ICD (mesa-vulkan-drivers); GPU recipes use it when present.
# Older Mesa names it lvp_icd.x86_64.json; Mesa 25+ (Ubuntu 26.04) lvp_icd.json.
lvp := if path_exists("/usr/share/vulkan/icd.d/lvp_icd.x86_64.json") == "true" { "/usr/share/vulkan/icd.d/lvp_icd.x86_64.json" } else { "/usr/share/vulkan/icd.d/lvp_icd.json" }

# Python for the pytest suites: the bootstrap venv when present (system python3 fallback).
py := if path_exists(".venv/bin/python3") == "true" { ".venv/bin/python3" } else { "python3" }

# Explicit shared-target policy. Unset mode keeps bare Cargo and user defaults.
# The effective pre-push hook reaches these same commands via pre-push-check.
cargo := if env_var_or_default("TZE_HUD_SHARED_TARGET_GUARD", "") == "" { "cargo" } else { py + " scripts/cargo_source_guard.py --" }
# Authoring, test and lint commands cooperate with local gate admission.
build := py + " tools/_capacity.py -- " + cargo
gpu := py + " tools/_capacity.py --gpu --"
deny_probe := if env_var_or_default("TZE_HUD_SHARED_TARGET_GUARD", "") == "" { "cargo deny --version" } else { py + " scripts/cargo_source_guard.py --tool-available deny --version" }

# Default recipe: fast compilation gate
default: check

# Offline authoring: the real windowed build/capture seam, without a HUD listener.
# Arguments go unchanged to the example; compilation is separate from warm timing.
[positional-arguments]
render-scene *args:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -f "{{lvp}}" ]] || { echo 'required llvmpipe ICD is missing' >&2; exit 1; }
    export VK_ICD_FILENAMES="{{lvp}}" HEADLESS_FORCE_SOFTWARE=1 TZE_HUD_REQUIRE_GPU=1
    {{gpu}} {{cargo}} run --quiet -p render_artifacts --bin render-scene -- "$@"

# CPU retained WidgetRenderPlan/resvg mode of the same authoring binary.
[positional-arguments]
render-widget *args:
    {{build}} run --quiet -p render_artifacts --bin render-scene -- "$@"

# ── Authoritative Gate, Landing & Structural Guards ──────────────────────────

# Authoritative hermetic, committed-tree, offline gate.
[positional-arguments]
gate *args:
    {{py}} tools/gate "$@"

# Sole development route to main: validate trailers, lock, rebase, squash, gate, FF push.
[positional-arguments]
land *args:
    {{py}} tools/land "$@"

# Independent cold post-landing watcher for origin/main.
[positional-arguments]
watch-main *args:
    {{py}} tools/watch-main "$@"

# Scheduled depth-lane campaigns outside the fast merge gate (fuzz, perf, gpu, gestures, benchmark, mutation).
[positional-arguments]
depth-lane *args:
    {{py}} tools/depth-lane "$@"

# Offline workspace crate dependency-direction guard.
check-layers:
    python3 tools/check-layers

# Markdown integrity guard: opening H1 titles, closed fences, relative links, heading anchors.
check-docs:
    python3 tools/check-docs

# Specification requirement traceability guard (# Spec: REQ-... / // Spec: REQ-...).
check-traceability:
    python3 tools/check-traceability

# Replay immutable semantic compatibility baselines (compatibility/vMAJOR.MINOR.0/).
check-compatibility:
    python3 tools/check-compatibility

# Modular ephemeral local staging runner (create, swap, reset, open, check, record, gate).
[positional-arguments]
stage *args:
    python3 tools/stage "$@"

# Offline, reproducible release packager built strictly from committed HEAD.
[positional-arguments]
release-build *args:
    python3 tools/release-build "$@"

# Independent non-executing release bundle & receipt inspector.
[positional-arguments]
verify-release *args:
    python3 tools/verify-release "$@"

# ── Fast fail ────────────────────────────────────────────────────────────────

# Keep local execution receipts out of Git (enforced in tools/gate).
untracked-evidence:
    bash scripts/ci/check_untracked_evidence.sh

# No real host identifiers (tailnet IPs/names, private-key file names) in tracked files.
# Also applies the local denylist in ~/.config/tze-hud/host-identifiers.deny when present.
host-identifiers:
    python3 scripts/ci/check_host_identifiers.py

# Reject retired design citations, unresolved doc links to repository paths and
# pinned source snapshots, while preserving historical measurement data.
current-references:
    python3 scripts/ci/check_current_references.py

# Report lines per surface (Rust production/test, Python, Markdown); enforces nothing.
size-report:
    python3 scripts/ci/size_report.py --output-dir test_results/size-report

# cargo check: fast compilation gate (no codegen)
check:
    {{build}} check --workspace

# cargo fmt --check: formatting gate (enforced in tools/gate Phase 1)
fmt:
    {{cargo}} fmt --check

# Apply formatting (local helper; not part of the gate)
fmt-fix:
    {{py}} scripts/cargo_source_guard.py --refuse-frozen-helper
    cargo fmt

# cargo clippy: all targets + calibration headless cfg, deny warnings (enforced in tools/gate Phase 1)
clippy:
    {{build}} clippy --workspace --all-targets --features benchmark/headless -- -D warnings

# Git supplies all proposed ref tuples; direct invocation checks current HEAD.
[positional-arguments]
pre-push mode="head":
    #!/usr/bin/env sh
    exec {{py}} scripts/pre_push.py "$1"

# Selection belongs to pre-push; include calibration headless cfg, not only changed crates.
[private]
pre-push-check:
    python3 scripts/ci/check_host_identifiers.py
    {{cargo}} fmt --all --check
    {{build}} clippy --workspace --all-targets --features benchmark/headless -- -D warnings

# ── Tests ────────────────────────────────────────────────────────────────────

# Unified test runner (tools/run-tests). Pass optional filters for fast targeted runs.
[positional-arguments]
test *filters:
    python3 tools/run-tests --python-exe {{py}} "$@"

# Graph-derived affected tests since BASE (default: merge-base with origin/main).
[positional-arguments]
test-affected *args:
    python3 tools/affected-tests "$@"

# GPU tests on llvmpipe only: compositor render tests and runtime pixel_readback.
# Fails if the llvmpipe ICD is missing; GPU tests must run, never skip.
# Builds first so the 15-minute timeout bounds test execution, not compilation.
test-gpu:
    test -f {{lvp}} || { echo "missing {{lvp}} (install mesa-vulkan-drivers)"; exit 1; }
    {{build}} test -p tze_hud_compositor --all-targets --no-run
    {{build}} test -p tze_hud_runtime --test it --features dev-mode --no-run
    VK_ICD_FILENAMES={{lvp}} HEADLESS_FORCE_SOFTWARE=1 LLVMPIPE_CI=1 TZE_HUD_REQUIRE_GPU=1 \
        {{gpu}} timeout 900 {{cargo}} test -p tze_hud_compositor --all-targets
    VK_ICD_FILENAMES={{lvp}} HEADLESS_FORCE_SOFTWARE=1 LLVMPIPE_CI=1 TZE_HUD_REQUIRE_GPU=1 \
        {{gpu}} timeout 900 {{cargo}} test -p tze_hud_runtime --test it --features dev-mode pixel_readback::

# Pure-Python contract tests for the versioned idle artifact gate and its
# startup-atomic Windows launcher.
idle-efficiency-checker:
    python3 scripts/ci/test_check_idle_efficiency.py
    python3 scripts/ci/test_run_quiescent_efficiency_script.py

# Integration headless suites (runs every integration target)
test-integration:
    if [ -f {{lvp}} ]; then export VK_ICD_FILENAMES={{lvp}}; fi; \
    HEADLESS_FORCE_SOFTWARE=1 {{gpu}} {{cargo}} test -p integration --tests

# Pure-Python suites (pytest + scripts/ci + tools/tests)
# Needs scripts/requirements-dev.txt; `just bootstrap` installs it into .venv.
test-python:
    python3 tools/run-tests --python-exe {{py}} --python-only

# Tier-L gesture checks (local only, not in `ci`): builds the Linux HUD and drives it
# on a private Xvfb display with XTEST input; `python3 scripts/ci/hud_gestures.py --list`
# names the scenarios. Needs Xvfb, xdotool, xmodmap, libxkbcommon-x11-0, libxcb-xkb1 and
# mesa-vulkan-drivers. Artifacts land in test_results/gestures/<sha>/.
gesture *scenarios:
    {{build}} build -q --profile release-dev -p tze_hud_app
    CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" {{gpu}} python3 scripts/ci/hud_gestures.py \
        --exe "$({{cargo}} metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')/release-dev/tze_hud" \
        {{scenarios}}

# Deterministic LLM-facing token-footprint gate (enforced by tools/run-tests)
token-footprint:
    mkdir -p test_results/token-footprint
    {{build}} test -p benchmark --features headless --bin token_footprint_calibration
    if [ -f {{lvp}} ]; then export VK_ICD_FILENAMES={{lvp}}; fi; \
    HEADLESS_FORCE_SOFTWARE=1 {{gpu}} {{cargo}} run -p benchmark --features headless \
        --bin token_footprint_calibration -- \
        --output test_results/token-footprint/measurement.json
    if [ -f {{lvp}} ]; then export VK_ICD_FILENAMES={{lvp}}; fi; \
    HEADLESS_FORCE_SOFTWARE=1 {{gpu}} {{cargo}} run -p benchmark --features headless \
        --bin token_footprint_calibration -- \
        --output test_results/token-footprint/repeat.json
    cmp test_results/token-footprint/measurement.json test_results/token-footprint/repeat.json
    python3 scripts/ci/check_token_footprint.py \
        --measurement test_results/token-footprint/measurement.json \
        --baseline scripts/ci/token_footprint_baseline.json \
        --output test_results/token-footprint/gate-report.json

# vertical_slice production config boot (also runs inside tools/run-tests)
production-boot:
    if [ -f {{lvp}} ]; then export VK_ICD_FILENAMES={{lvp}}; fi; \
    HEADLESS_FORCE_SOFTWARE=1 \
        {{gpu}} {{cargo}} test \
            -p vertical_slice \
            --test production_boot \
            -- --nocapture

# Canonical app production config boot (also runs inside tools/run-tests)
canonical-app-boot:
    if [ -f {{lvp}} ]; then export VK_ICD_FILENAMES={{lvp}}; fi; \
    HEADLESS_FORCE_SOFTWARE=1 \
        {{gpu}} {{cargo}} test \
            -p tze_hud_app \
            --test production_boot \
            -- --nocapture

# ── Static analysis ──────────────────────────────────────────────────────────

# Verify dev-mode is not enabled in any package's default build, incl. the release binary closure (enforced in tools/gate)
# Cargo metadata only; native Windows release builds run separately via release-build / Windows hosts.
dev-mode-guard:
    {{cargo}} metadata --format-version 1 --no-deps \
        | python3 scripts/ci/check_dev_mode_defaults.py

# Unused dependencies via cargo-machete (cargo install --locked cargo-machete).
# Needs no build. False positives go in [package.metadata.cargo-machete] ignored.
deps-unused:
    {{cargo}} machete

# Tool-gated local recipes. If the tool is missing the recipe prints "SKIPPED: <reason>"
# and exits 0 (so `just ci` still runs on machines without it); `tools/gate` requires
# pinned host tools via tools/host-tools.json and fails closed when required tools are absent.

# clippy on the windows-gnu cross-target (also run in tools/gate Phase 1 when target is installed).
# Needs `rustup target add x86_64-pc-windows-gnu`; no MinGW compiler for lint.
# The portable blake3 backend is scoped to this command. build-windows still needs MinGW.
clippy-windows-gnu:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! rustup target list --installed | grep -qx x86_64-pc-windows-gnu; then
        echo "SKIPPED: clippy-windows-gnu needs the rustup target (rustup target add x86_64-pc-windows-gnu)"; exit 0
    fi
    CARGO_FEATURE_PURE=1 {{build}} clippy \
        -p tze_hud_runtime \
        -p tze_hud_compositor \
        -p tze_hud_config \
        --target x86_64-pc-windows-gnu \
        -- -D warnings

# Dependency advisory/license policy (offline licenses/bans/sources run in tools/gate; online advisories run locally here).
cargo-deny:
    #!/usr/bin/env bash
    set -euo pipefail
    if {{deny_probe}} >/dev/null 2>&1; then
        :
    else
        probe_status=$?
        # The guarded probe uses 1 only for a completed unavailable-tool probe;
        # admission/postcheck errors (86) must never become a missing-tool skip.
        if [[ -n "${TZE_HUD_SHARED_TARGET_GUARD:-}" && "$probe_status" -ne 1 ]]; then
            exit "$probe_status"
        fi
        echo "SKIPPED: cargo-deny not installed (cargo install --locked cargo-deny)"; exit 0
    fi
    {{cargo}} deny check advisories licenses bans sources

# Advisory dead-item list for one crate: narrows its pub items to pub(crate) in a
# temp copy (keeping names other crates use) and prints rustc dead_code warnings.
# Example: just dead-code tze_hud_telemetry
dead-code crate:
    {{py}} scripts/cargo_source_guard.py --refuse-frozen-helper
    python3 scripts/dead_code.py {{crate}}

# ── Dev host ─────────────────────────────────────────────────────────────────

# Idempotent; re-run after adding deps. `just bootstrap --check` reports only.
# Includes mold and native-Linux Cargo flags, preserving existing user settings.
# Cross-builds keep their own target linker/flags; no system ld is replaced.
# Install or report everything this dev host needs
bootstrap *args:
    {{py}} scripts/cargo_source_guard.py --refuse-frozen-helper
    scripts/dev-bootstrap.sh {{args}}

# Output: target/x86_64-pc-windows-gnu/release/tze_hud.exe. Pass e.g. `-j 8` on low-RAM hosts.
# Cross-build the HUD exe from Linux/WSL (needs `just bootstrap`)
build-windows *args:
    {{cargo}} build --release --target x86_64-pc-windows-gnu -p tze_hud_app --bin tze_hud {{args}}

# Update only the verified local Windows dev HUD, preserving its config/pairing.
dev-run dev_dir host="":
    bash scripts/dev-run.sh --dev-dir {{quote(dev_dir)}} --host {{quote(host)}}

# ── Full local recipe sweep ──────────────────────────────────────────────────

# Convenience local sweep over working-tree recipes. Use `just gate` for the
# authoritative hermetic offline gate on a committed tree. GPU and pixel_readback
# tests are included via `test` (requiring Mesa llvmpipe). clippy-windows-gnu and
# cargo-deny print "SKIPPED: <reason>" when optional local tools are absent.
# Excluded by design: native Windows host checks and scheduled depth-lane runs (`just depth-lane`).
ci: untracked-evidence host-identifiers current-references check-docs check-traceability check-layers fmt dev-mode-guard deps-unused cargo-deny clippy clippy-windows-gnu test production-boot canonical-app-boot
