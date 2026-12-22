# Direct Landing Policy (`tools/land`)

`just land` (invoking [`tools/land`](../../tools/land)) is the sole development path to `main`. Never force-push `main`, never create merge commits on `main`, and never push directly to `main` around `tools/land`.

## Pre-Flight Hygiene

`tools/land` refuses to run if any of the following hold:

- Current `HEAD` is on `main` or detached (`HEAD` must point to a non-`main` local branch).
- Any staged, unstaged, or untracked files exist (`git status --porcelain=v1 -z --untracked-files=all` must be empty regardless of caller git config).
- Any git submodules exist in the repository tree.

`tools/land` unsets caller repo-selecting git environment variables (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_COMMON_DIR`, `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`) and sets `GIT_NO_REPLACE_OBJECTS=1` for every git operation.

## Governance Trailers

Trailers are validated on the tip commit **before** rebasing or squashing, and re-validated **after** rebasing onto `origin/main` against the actual rebased diff:

1. **`Review:` (always required):**
   - `Review: none — <reason>` (em-dash `—` or `--` accepted; `<reason>` must be non-empty)
   - `Review: <N> round(s) — <summary>` (positive integer `<N>`, non-empty `<summary>`)
   - `tools/land` mechanically refuses `Review: none` whenever the diff relative to `origin/main` touches high-risk paths (`.github/`, `app/tze_hud_app/minisign.pub`, `tools/`, `justfile`, `.config/nextest.toml`, `scripts/ci/`, `rust-toolchain.toml`, `Cargo.toml`, `Cargo.lock`, `deny.toml`) **or** deletes, moves, or renames any test file (`tests/**`, `**/tests/**`, `**/test_*.py`, `**/*_tests.rs`). This `HIGH_RISK_*` list is a client-side review-discipline check, not a server-side approval gate; server-side protection for `.github/workflows/**`, `app/tze_hud_app/minisign.pub`, and the `windows-release` Environment lives on GitHub.
2. **`Scope-Review:` (required when adding requirement IDs):**
   - Whenever the diff introduces new `REQ-<DOMAIN>-<NNN>` requirement IDs in [`docs/invariants.md`](../invariants.md) or `docs/engineering/**`, require `Scope-Review: <summary>` confirming an adversarial fresh-context check for duplication, overlap, cost/value, and spec fidelity.
3. **`Removes-Requirements:` (required when removing requirement IDs):**
   - Whenever the diff removes existing `REQ-<DOMAIN>-<NNN>` requirement IDs from tracked spec docs, require `Removes-Requirements: REQ-...[, REQ-...]` explicitly naming every removed ID so stale branches cannot silently drop specifications.

## Clone-Local Serialization

Before fetching and integrating, `tools/land` acquires an exclusive `flock` on `<git-common-dir>/tze-land.lock` (shared across all worktrees of the clone) and holds it until push completes or fails.

- The lock file descriptor is marked close-on-exec (`O_CLOEXEC`) and never inherited by child processes (`git`, `tools/gate`, tests).
- Wait time spent acquiring the lock is measured and reported separately from gate execution time.

## Integrate, Squash, Gate, Push

Inside the lock, `tools/land` loops up to 5 attempts:

1. **Private fetch:** Fetch `origin/main` into a private ref `refs/tze-land/origin-main` (`git fetch --no-tags --no-write-fetch-head origin +refs/heads/main:refs/tze-land/origin-main`), never mutating `FETCH_HEAD`.
2. **Integrate & squash onto latest `main`:**
   - Work in an ephemeral detached worktree or temporary branch/index so the caller's branch ref is never rewritten until push succeeds; on conflict or rebase error, abort cleanly and leave the caller's branch and working tree completely untouched.
   - Squash multi-commit branches into a single commit on top of `refs/tze-land/origin-main`, preserving the tip commit's subject, author, body, and trailers, and appending earlier branch commit subjects under an `Included commits:` section when the branch had more than one commit.
   - Re-check governance trailers against the exact squashed diff (`origin/main..SQUASHED`).
3. **Gate the exact fixed commit:**
   - Extract `tools/gate` directly from the fixed squashed commit's git object store (`git show <commit>:tools/gate`), never from the working tree.
   - Execute that extracted gate against `<commit>`.
   - Require **both** exit status `0` **and** a recorded pass marker at `<git-common-dir>/tze-cache/gate-pass/<tree-hash>` matching `<commit>`'s exact git tree OID (catching truncated or no-op gate scripts).
4. **Fast-forward push with concurrency retry:**
   - Push only the gated commit with a plain fast-forward push: `git push origin <commit>:refs/heads/main`.
   - If the push is rejected, re-fetch `refs/tze-land/origin-main`:
     - If `origin/main` advanced while the gate ran, retry from step 2 (up to 5 total attempts).
     - If `origin/main` did **not** move, fail immediately with the remote error (e.g., permission or ruleset rejection).
5. **Safe local branch update:**
   - Only after `git push` succeeds, check whether the caller's branch ref still points to the pre-land tip OID.
   - If unchanged, advance the local branch ref to `<commit>` (updating the worktree cleanly to match).
   - If the branch gained new commits mid-gate, leave those commits intact and print the exact `git rebase --onto <commit> <old-tip> <branch>` command.

## Tamper-Resistance Limit & Applicability

- **Applicability:** Because `tze-hud` is classified **not production-sensitive** on `main` (single-owner local desktop binary; no automated production deployment or hosted customer data; signed public Windows releases cut on demand via `.github/workflows/release-windows.yml` behind the owner-approved `windows-release` Environment), `tools/land` targets `main` directly.
- **Cooperative & audit control only:** `tools/land`, `tools/gate`, client-side trailers (`Review:`, `Scope-Review:`, `Removes-Requirements:`), and high-risk path checks defend against accident, host drift, and missed checks. They are **not** adversarial cryptographic enforcement against a compromised local push credential or intentional client-side bypass.
- **Independent second look:** Until server-side verification exists, [`tools/watch-main`](../../tools/watch-main) runs cold (`--no-reuse`) from an independent, unshared clone to detect bypassed gates, unkeyed host drift, flaky tests, and non-fast-forward history rewrites.

## GitHub Server-Side Branch Protection

The GitHub `main` branch protection cutover on `tzeusy-org/tze-hud` is **completed**: server-side rules preserve `deletion` and `non_fast_forward` while `pull_request`, `merge_queue`, and `required_status_checks` have been removed so `tools/land` can fast-forward push directly to `main`. See [`tooling-spec.md`](tooling-spec.md#github-ruleset-cutover).

## Merged Branch Cleanup

Hosted branch-pruning workflows are retired (hosted CI cannot inspect local worktrees). Preview merged remote `agent/*` branches locally with `bash scripts/prune-merged-branches.sh --dry-run` (default read-only mode), which preserves `--merged origin/main` reachability checks, active local worktree protection (`git worktree list --porcelain`), `agent/*` namespace scoping, and `--force-with-lease` ref leases. Do not enable automated remote deletion or pass `--execute` without explicit owner authorization.
