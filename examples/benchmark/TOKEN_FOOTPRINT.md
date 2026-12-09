# Token-footprint calibration

This Layer-3 calibration measures the exact JSON-RPC request and response
bodies of the canonical MCP flows against a real headless runtime and its MCP
HTTP server:

| Flow | Calls |
|---|---|
| `tools_list` | `tools/list` |
| `discover` | `hud_surfaces` (default zones plus one gauge widget) |
| `zone_publish` | `hud_publish` of a notification |
| `widget_publish` | `hud_publish` of one widget param |
| `portal` | `hud_publish` (attaches and publishes), `hud_input` poll, `hud_input` ack, `hud_clear` |
| `error` | `hud_publish` to an unknown zone |

`token_footprint_flow.py` drives the flows with standard `tools/call`
requests. The fixture fixes ids, content, order, and the portal input. HTTP
headers and credentials are excluded. No model or external network call
occurs.

The exact canonical portal attachment synchronously injects the one fixed reply
after the Hub unlocks and before its snapshotted response returns. Fixture work
then waits for that same portal's clear, which follows the real 1000ms input poll
and default-zero ACK; an initially absent or foreign portal does not permit
choice work. Choice probes/layout stop before the existing readiness pipe releases
the driver's default-zero choice poll/ACK. This removes fixture overlap, not
external contention: the runtime's finite busy/error and retention semantics stay
unchanged. Each one-call ask (`notification_choice_wait`, then
`notification_choice_labels`) is re-armed by its own stdout marker after the
previous flow completes. The calibration freezes the scene clock at startup,
so a reply's `expires_in_ms` equals its TTL and the label-only flow, whose
card expires with its wait, measures byte-identically across runs. The three calibration test parents run without initializing a GPU;
the two measured executions still use the real headless runtime.

Each operation records two measures:

- **Wire** (`request`, `response`, `total`): the full JSON-RPC bodies.
- **Model-visible** (`model_visible`): what enters the model's context — the
  tool name and arguments, plus the result text (for `tools/list`, the tool
  array). The JSON-RPC envelope (about 50 tokens per call) never reaches the
  model.

`tiktoken-rs` 0.12.0 counts each text with the bundled `o200k_base`
vocabulary. Operation and flow totals are integer sums. The tokenizer,
vocabulary, flow version, fixture, and flow fingerprints make incompatible
baselines fail closed.

CI runs the calibration twice and requires byte-identical JSON. It then checks
two things against `scripts/ci/token_footprint_baseline.json`:

- **Budgets:** each flow's model-visible tokens must stay at or under the
  ceiling in `budgets` (the targets in `docs/api.md`).
- **Regressions:** every metric is compared with the baseline:

```text
measured * 100 > baseline * 105  => fail
baseline < measured <= 105%      => warning
measured < baseline              => improvement
```

Run locally:

```bash
mkdir -p test_results/token-footprint
HEADLESS_FORCE_SOFTWARE=1 cargo run -p benchmark --features headless \
  --bin token_footprint_calibration -- \
  --output test_results/token-footprint/measurement.json
python3 scripts/ci/check_token_footprint.py \
  --measurement test_results/token-footprint/measurement.json \
  --baseline scripts/ci/token_footprint_baseline.json \
  --output test_results/token-footprint/gate-report.json
```

The checked-in values are the comparison authority. Their approval status is
`owner_approved`, or `pending_owner_review` while the owner reviews a new
baseline in its PR; a pending baseline is compared in full but reports at best
`warning`. The gate fails closed with `baseline_incompatible` on any other
approval status, a missing decision reference or budgets, or a change to the
compatibility identity
(tokenizer, fixture fingerprint, flow version, flow fingerprint, or operation
set). An intentional change re-records the baseline with owner approval.

## Whole-session flows and transcript meter

Beside the nine per-call canonical flows, `scripts/ci/check_token_footprint.py`
composes and gates two whole-session model-visible flows from existing measured
artifacts (`client_layer.skill_bodies`, `flows`, and `production_discovery.new`)
without altering canonical flow fingerprints or per-call budgets:

| Session flow | Composition (model-visible o200k tokens) | Baseline | Budget |
|---|---|--:|--:|
| `one_question_session` | `th-hud-publish` skill + `tools_list` + `production_discovery` + `notification_choice_wait` | 1,948 | ≤ 2,050 (target ≤ 1,750 after cheaper-ask) |
| `twenty_turn_portal_session` | `hud-projection` skill + `tools_list` + `production_discovery` + 20× `portal.1_publish_attach` + 2× `portal.2_input_poll` + 2× `portal.3_input_ack` + `portal.4_clear` | 3,186 | ≤ 3,346 |

Both session flows enforce hard ceilings (`budgets.session_flows`) and the same
exact 5% regression rule against `session_flows` in
`scripts/ci/token_footprint_baseline.json`, failing closed on missing or
malformed inputs.

To measure real local Claude Code sessions by stage (`skill_load`, `tools_list`,
`discovery`, `publish`, `input_wait`, `clear_hold`, and `total_hud`), run:

```bash
python3 scripts/hud_transcript_tokens.py --last 10
```

Pass `--json` for machine-readable output, `--only-hud` to filter to sessions
with HUD activity, or `--approx` for the deterministic `chars/4` offline
estimator when `tiktoken` is not installed.
