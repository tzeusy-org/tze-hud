# Engineering Principles

This repository operates so humans and AI agents work in parallel on shared machines and land small, verified changes directly to `main` without taking correctness on faith.

## Core Invariants

1. **The test suite is the merge authority.** A change is safe on `main` because `tools/gate` and `tools/run-tests` prove it, not because a reviewer clicked approve. Every delivered requirement is pinned by tests. A red `main`, a flaky test, or an escaped bug is the highest-priority defect.
2. **Direct landing on `main`.** There are no pull requests, no merge queue, and no hosted CI duplicating local checks. One local gate (`just gate` / `tools/gate`) decides mergeability, and one landing command (`just land` / `tools/land`) is the sole development route to `main`. `.github/workflows/release-windows.yml` is strictly an on-demand Windows MSVC release, Windows-only pre-publish smoke, and signing workflow (`v*` tags and manual dispatch on `main`/`v*`), never PR or merge-queue CI.
3. **Velocity with integrity.** Fast iteration is the default; integrity is the hard limit. Skipping, muting, quarantining, retrying until green, or weakening assertions to get past a failure is forbidden.
4. **Architecture serves fast, isolated testing and local staging.** Crate and module boundaries keep test inputs small and every component independently runnable, swappable, and resettable without fixed ports, global state, or ambient defaults.

## Applicability & Boundaries

- **Production-sensitivity verdict (`not production-sensitive` for `main`):** `tze-hud` is a single-owner local desktop binary with zero multi-tenant SaaS deployment, no customer data hosted on `main`, and no automated production rollout triggered by commits on `main`. Direct landing onto `main` via `tools/land` is therefore appropriate. Signed public Windows releases run only on demand via `.github/workflows/release-windows.yml` behind the owner-approved `windows-release` GitHub Environment (`MINISIGN_SECRET_KEY` scoped exclusively to that environment); landing a commit on `main` never publishes a public release.
- **Tamper-resistance limit:** Local `tools/land`, `tools/gate`, client-side governance trailers, and high-risk path checks are cooperative and audit controls against accident, drift, and missed verification—not adversarial cryptographic enforcement against a compromised local push credential or deliberate host tampering. Until server-side enforcement exists, the independent cold post-landing watcher (`tools/watch-main`) running from an unshared clone is the second look.
- **Linux-only gate OS boundary:** `tools/gate` is authoritative on Linux (including `x86_64-pc-windows-gnu` cross-target Clippy on `tze_hud_runtime`, `tze_hud_compositor`, and `tze_hud_config` when the target is installed). Native Windows MSVC linking, Windows boot/install smoke, Windows overlay/WARP gestures, and hardware GPU scanout remain outside the Linux fast gate and run separately on Windows hosts (see [Windows development](../development/windows.md)).

## Contributor Accountability

Every human or agent landing a change to `main` owns three obligations:

- **Backward compatibility:** Retained data, persisted config/agent formats, public MCP/gRPC contracts, and running environments keep working. Evolve external contracts through compatible expand/migrate/contract steps; delete obsolete internal paths immediately.
- **Adversarial review matched to risk:** Run `0` to `N` review rounds by an independent reviewer with fresh context attempting to break the change—focusing first on what the suite misses (untested scenarios, surviving mutations, unobserved outputs). A round is clean when it finds no defects (or only missing tests that are shown to fail against the broken or mutated behavior). Stop and split or rethink after 4 unclean rounds.
  - **High-risk changes require at least 1 review round:** commit/state/identity invariants, retained formats, public MCP/gRPC contracts, release workflows and signing keys (`.github/`, `app/tze_hud_app/minisign.pub`), gate/runner/landing tooling (`tools/`, `justfile`, `.config/nextest.toml`, `scripts/ci/`), deleting/weakening tests, or environment reset logic.
  - **Trivial changes** (typos, comments, isolated low-risk fixes with complete test coverage) may declare `Review: none — <reason>`.
- **Freshness:** Rebase onto the latest `origin/main` before starting work and before landing. Land small, cohesive changes frequently.

## Red-Main Protocol

When `main` fails verification (`tools/watch-main` reports exit `1` or a contributor observes a regression on `main`):

1. Coordinate through Beads (`bd list`) and `git worktree list` before starting work so agents do not duplicate fixes.
2. Fix forward only when the root cause is obvious and the fix is small; otherwise immediately revert the offending landing (any agent may revert).
3. Close every escape with a deterministic regression test that fails on the broken behavior and passes with the fix.

## Scheduled Depth Lane, Curation & Pursuit

- **Depth lane (outside the fast gate):** Heavier non-blocking campaigns—orchestrated by [`tools/depth-lane`](../../tools/depth-lane) (`just depth-lane`) with rotating randomized property seeds, long crash/fault histories, targeted mutation tests, timed latency/p99 assertions (`TZE_HUD_PERF_ASSERT=1`), strict llvmpipe GPU and Linux gesture suites, constrained-envelope benchmarks, plus native Windows WARP/overlay checks on Windows hosts—run outside `tools/gate`. Every bug uncovered becomes a deterministic regression test inside the gate.
- **Curation rounds:** Run whenever the gate emits the 80% wall-clock budget warning, when test count doubles, or on a 2-week cadence. Measure per-suite cost, merge or rewrite implementation-welded tests, and delete redundancies while preserving requirement coverage.
- **Pursuit rounds:** Run periodic fresh-context audits judging core surfaces against the ideal architecture, ranking the highest-leverage moves, and landing small reversible improvements immediately.

## Related Contracts

- [Landing Policy](landing-policy.md) — `tools/land` contract, trailers, locking, and fast-forward push rules.
- [Test Suite Rules](testing-rules.md) — zero hidden failures, determinism, traceability, layer guards, and anti-bloat.
- [Tooling Specification](tooling-spec.md) — executable contracts for `tools/gate`, `tools/run-tests`, `tools/watch-main`, caching, staging, compatibility, and offline packaging.
