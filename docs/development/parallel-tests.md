# Testing with parallel agents

Give each agent a separate Git worktree and Cargo target. Use the same offline
dependency store and Python environment. Keep writable build output, nextest
reports and working files private to the checkout. When using a managed target,
follow the [source freshness policy](source-freshness.md). Keep one Cargo writer
per checkout, including IDE checks. Cargo lock wait counts against the suite
timeout.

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
| Validate the full committed tree | `just gate` |

Repeat `--package` or `--suite` to select their union. Filters are literal
substrings, matched against nextest names, pytest node IDs or unittest IDs.
Multiple substrings use OR. Zero matches across the selection fail. A bare
filter still discovers every language. Supply a package or suite to avoid that
work. Affected runs use the same runner offline. Pass a base revision explicitly
when the checkout has no origin/main.

Rust suites are `rust-workspace`, `rust-integration` and
`token-footprint`. The last runs the two measurements and baseline check and
does not accept case filters. Selecting the benchmark package includes headless
calibration cases and, without case filters, the measurement check. Python suites
are `python-user-test`, `python-user-test-performance`, `python-scripts-tests`,
`python-scripts-ci`, `python-tools` and, when present, `python-tests`.

## Size the workers

The runner defaults to half the CPUs available to the process, between one
and twelve. Set `--jobs` per invocation. With one slot the suites run serially.
With more, Python subprocesses overlap one Cargo lane, with the remaining
slots assigned to nextest and Cargo builds. The busiest pytest suite uses
separate processes with identical collection and disjoint case lists.
Results print in plan order. A pytest shard time is the longest worker time.
No plugin installation is needed.

This is a per-run limit. Tests can create their own threads and subprocesses.
For four simultaneous agents on a 20-CPU machine, start with two slots each
and reserve capacity for compiling and landing. Adjust using actual queue
time, memory pressure and throughput. Keep independent full gates rare.
The landing lock serializes integration across worktrees of one clone.
GPU serialization only covers a single nextest invocation.

## Before scaling up

- Measure one, four and twelve concurrent worktrees with the same edits.
  Compare wall time, Cargo lock wait, peak memory, disk growth and failure
  counts. Keep cold builds separate from warm runs. Check that each run
  observes identical test IDs and its own outputs.
- Coordinate host-wide compile and llvmpipe capacity before increasing full
  gate concurrency. Keep separate worktree targets and bound their retention.
- Replace remaining IPC sleeps and real-time polling with explicit readiness,
  completion or injected time. Check the live adapter reply lane and upload
  rate limiter first. Preserve the original failures and never retry to green.
- Keep the [full gate](../engineering/tooling-spec.md) as landing authority.
  The affected planner depends on explicit mappings for non-Cargo inputs.
  Update the mappings and their regression tests together when fixtures move.
