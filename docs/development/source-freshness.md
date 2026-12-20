# Shared Cargo target source identity

Isolated checkouts can supply incompatible cached types or test binaries when
they reuse one local Cargo target. Two observed runs in October 2026 did so:
three-field `WorkCounts` source loaded seven-field metadata (`E0063`), and a
three-argument projection caller loaded another checkout's two-argument metadata
(`E0061`). The latter run had already passed 3,064 Rust tests with zero skips.
Those passes did not establish that the later integration compilation used the
declared source. The complete Cargo-internal cause remains unproved.

Use the repository's opt-in source-binding policy for worker targets.
Independent Cargo/GPU work may run concurrently when coordinator scheduling
stays within available host CPU, memory and GPU capacity. The coordinator
explicitly selects **one target under HOME per checkout** (worktree), empty
when first bound. That target belongs exclusively to that checkout: successive
commits in the checkout reuse it warm; the guard refuses it to any other
checkout. The guard protects that target's source identity. The separate
[Linux scheduler](parallel-tests.md) coordinates worker slots, target writers
and GPU access for cooperating commands. Neither mechanism changes source
mtimes or redirects the selected target. The coordinator deletes targets
under the [retention rule](#retention). Existing test and
performance evidence requirements remain unchanged; timings collected
alongside unrelated work are contention-affected observations, not isolated
benchmark evidence.

```sh
# TARGET_EPOCH is an explicit new path supplied by the resource coordinator.
export TZE_HUD_SHARED_TARGET_GUARD=1
export CARGO_TARGET_DIR="$TARGET_EPOCH"
just check
just clippy
just test --offline -p tze_hud_telemetry
just pre-push
just land
```

Keep the same target and opt-in environment through local pre-push checks.
The hermetic gate invoked by `just land` always builds its own exported tree
with separate private targets. The
effective pre-push hook selects its existing checks, which inherit this guard
through `just pre-push-check`. A push whose existing selector needs no Cargo
checks still takes that established fast path. Hook configuration, ref selection
and the hook lock are unchanged. The hook lock serializes hook runs; the target
binding lock protects its target. Neither provides host-wide Cargo/GPU
exclusion.

When enabled, local `just check`, `just clippy`, pre-push and the editable
test runner pass their Cargo commands through `scripts/cargo_source_guard.py`.
The affected planner reads workspace metadata before launching that runner.
`cargo-deny` distinguishes a completed unsuccessful availability probe from guard
refusal or abnormal child termination; only the completed probe retains its
existing `SKIPPED` behavior. Cargo arguments,
features, profiles, targets, nextest groups/retries, GPU controls, slack and
timeouts remain those of the recipes. An unset variable disables the source
check. Linux resource admission applies independently. Other nonempty opt-in
values refuse. Direct Cargo and arbitrary scripts are outside this policy.
All writers of a guarded target must cooperate.

## Binding and supported inputs

The guard requires execution from a checkout root, an absolute target outside
the repository/source fixtures, a clean index matching HEAD and materialized
content matching its Git objects. It hashes raw tracked bytes, names and modes,
canonical checkout/common-Git paths, actual HEAD, supported Cargo configuration,
the selected Rust 1.88 compiler identity and guard code. The four tracked
`.beads` administration files are not build inputs and cannot be declared as
build source. All other tracked files are
included: separate integration tests, build scripts, lockfiles, protos, bundled
fonts, SVG/TOML bundles, manifests, compile-time docs and test fixtures.
`CARGO_MANIFEST_DIR` therefore cannot silently refer to another checkout.

Built-in Git line-ending conversion is supported without changing Git config.
Hidden index flags do not exempt changed bytes. Tracked symlinks must resolve
inside tracked source. Nonignored untracked files, ignored inputs in Cargo
package/asset/config roots, missing/sparse entries, Gitlinks, external path
dependencies and custom Git filters are refused. Generated `OUT_DIR`, receipts,
targets, worktrees, private operations files and Python caches are not hashed as
new source. Future compile/test inputs must be tracked within this supported
closure; external or ignored inputs require an explicit policy change.
Native Windows checkouts must materialize their tracked symlinks; Git's plain
file placeholders for disabled symlinks are outside this supported envelope.

Recognized manifest declarations have a finite path policy: `lib.path`, paths
in the `bin`/`example`/`test`/`bench` arrays, a string `package.build`, literal
`workspace.members`/`default-members`, `package.workspace`, and path dependencies
or manifest patches must name internal files or package manifests. Both the
normalized declared path and its resolved destination must belong to the
effective hashed snapshot. This includes ordinary, target-specific and workspace
dependencies. Omitted build scripts keep Cargo's default discovery, and
`build = false` remains supported. Recognized tables, arrays and path values
must have supported types; malformed forms refuse with a fixed diagnostic before
Cargo. Workspace member globs and deprecated manifest `[replace]` are refused.

Each package must have a validated explicit `package.workspace` or a nearest
tracked internal `[workspace]` manifest. A standalone package can declare an
empty `[workspace]` to stop ancestor discovery. An absent internal anchor refuses
without reading any external ancestor `Cargo.toml`. This is a conservative limit
of the opt-in policy; ordinary Cargo standalone discovery remains available when
the guard is unset. The guard does not resolve Cargo's complete membership rules.

The checkout config and source-owned ancestor Cargo configs under HOME are
fingerprinted. Linked worktrees can inherit the main checkout's tracked
`.cargo/config.toml`; it is included too. Non-project Cargo config presence is
refused before opening its contents. External Cargo-home/config/build-directory
overrides, custom compiler wrappers, Cargo aliases/configured environment or
target runners, untracked/escaping manifest paths and a different `--target-dir`
are unsupported. An explicit override naming the same canonical target or a
tracked manifest is supported. The policy trusts provisioned system toolchains, immutable
host settings and Cargo's registry checksums; it does not inspect credentials or
system configuration outside HOME.

Cargo config `paths`, `[patch]` and `[source]` overrides are unsupported even
when they point to tracked internal files. Their config-relative semantics differ
from manifest paths; the guard refuses the sections without reading replacement
roots, directory sources or local registries. Other supported tracked target
configuration, including current rustflags/linker settings, retains its behavior.
Package/publish metadata such as `readme` and `license-file` is outside this
declared build-input policy; canonical guarded commands do not package or publish.
Arbitrary Rust module/include paths, build-script subprocess inputs, plugin or
generated inputs and runtime data are not discovered by parsing manifests. The
cooperative contract requires actual build/test inputs to be tracked; this finite
adapter does not prove closure for every possible TOML or local-file construct.

The receipt prints only HEAD and identity/invocation digests plus child status.
Application arguments and relevant compilation environment values are hashed,
never printed or stored. Registry/credential variables are not read. Cargo keeps
its existing responsibility for same-source features, profiles, target-specific
flags and build-script environment variants such as `TZE_HUD_CHANNEL` and the
Windows-GNU Clippy `CARGO_FEATURE_PURE` setting. This guard binds source; it does
not implement Cargo's general configuration fingerprinting.

## Refusal, interruption and lifetime

One bounded versioned marker and one nonblocking OS lock belong to each explicit
target. The marker contains hashes, HEAD and validity only. An existing nonempty
unbound target, a binding from another checkout or compiler, a malformed or
older-schema marker, symlink state or contention refuses before Cargo. A new
commit, source bytes or config in the bound checkout rebinds the target; Cargo
fingerprints rebuild what changed, as in any single-checkout build.
The guard marks the binding invalid before starting its owned Cargo child and
holds the target lock through the terminal result and source/config postcheck.
An interrupted, abnormally terminated or changed-source run cannot leave a
certified binding. A failed
child with a complete unchanged-source postcheck preserves its first exit code
and source binding; this does not authorize retrying a failed gate.
These snapshots detect observed changes within the cooperative frozen-source
contract; they do not prove prevention of arbitrary concurrent edits, an ABA
change restored between observations, or artifact tampering by another writer.

For a different checkout or compiler identity, the coordinator selects a
fresh empty target. The deliberate cost is conservative source hashing per
command; review fixups in one worktree stay warm. No target is allocated per
command or per commit. Source-mutating `fmt-fix`, host
`bootstrap`/install and `dead-code`'s temporary-source compile refuse in guarded
mode; run those separately with source-isolated resources.

Preserve the first failed receipt (logs, exit code, HEAD and the guard's
admitted identity line) beside the bead's evidence, not inside the target. A
passing test count or a later successful run does not diagnose the historical
failure. Source freshness and the separate unknown cache-deletion
investigation are distinct.

To roll back the harness, return to source-isolated targets before disabling the
opt-in guard. Do not continue cross-checkout reuse of a suspect target.
Linux/Windows-GNU build checks do not establish actual native Windows
execution, owner-visible HUD pixels or a production rendering repair.

## Retention

Owner-approved 2026-10-15. Build targets are disposable; receipts are evidence.

- A bead owns at most one target, tied to its worktree. The coordinator
  deletes it when the bead's PR merges or closes, or when the bead is closed
  without a PR, in the same step that removes the worktree.
- Receipts (gate logs, exit codes, screenshots, small evidence files) move to
  the bead's evidence directory first and are kept; Cargo `target/` trees,
  `retained-artifacts` copies of build outputs and baseline/candidate targets
  are not receipts.
- A comparison run (baseline vs candidate) deletes both targets once its
  numbers are recorded.
- Disk pressure is never an operator blocker while targets of merged, closed
  or abandoned beads remain: delete those first. Only an unexplained shortfall
  after that is escalated.
- A target is kept while its bead has an open PR, or no PR and is not closed.
- Artifact roots are `~/.tmp` and `~/.local/share/tze-hud-agent-tools`; name
  each directory `<bead-id>-…` with the exact bead id (`hud-ximtf.8-…`, not
  `hud-ximtf8-…`) so the beads cleanup scan can attribute it.

## Nextest leak diagnostics

With pinned Nextest 0.9.114 (commit
`9daab1c50cd0389236508435f71434f01aa2eca1`), `LEAK` means the test process
exited successfully but its captured output readers had not finished when the
post-exit leak timer fired. Its
[bundled default profile](https://github.com/nextest-rs/nextest/blob/9daab1c50cd0389236508435f71434f01aa2eca1/nextest-runner/default-config.toml#L100)
sets 200 ms with a passing result; this repository does not override it. The
generic Rust default is 100 ms, so it does not establish the effective profile
period. The historical effective timer was not separately traced. This diagnostic
does not establish a memory leak or a failed assertion.

The protected source-bound `7cd38fe0b7fc4f6c8367edfcb521134c258c7f89` full CI
reported 3,054 passed (one leaky), with all six stages exiting 0. The named case
`tze_hud_config::loader::unit_tests::test_duplicate_tab_name_produces_error`
was `LEAK` at 0.935 s; its captured Rust result was one passed, zero failed.
Preserve the original full-CI log SHA-256
`b56a8d0b5d20ee1465800e1d313dc42e4ba5650d1b2610c97b598ca004ad17f3`
and terminal receipt SHA-256
`7a55c5f5e28bccdb45d572e46b7bf4b08a56ce518b9927e5dc051757459ad7cc`.
The receipt lacks per-case pipe ownership and timing, so it cannot distinguish
an inherited writer from delayed output-reader completion. No product defect
was demonstrated. Adopted raw wait statuses 9/14 remain unattributed.

A causal follow-up needs the actual case PID/start identity, captured pipe
identities and writer lifetimes around exit. Endpoint child absence or a later
passing run cannot reconstruct that evidence. Disabling capture changes the
observed seam. Preserve the original result; do not weaken leak timeouts or
retry gates to erase the diagnostic.
