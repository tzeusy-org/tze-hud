# tze_hud

Read [vision](docs/vision.md) first, then [API](docs/api.md),
[invariants](docs/invariants.md), [scope and open checks](docs/scope.md)
and the [code map](docs/architecture.md). The retired doctrine, RFCs and
OpenSpec trees stay retired. Keep change evidence in PRs and beads.

## Rules

- Models state intent through MCP or resident gRPC. The Windows runtime
  owns geometry, z-order, visibility, rendering and animation. Keep
  TypeScript and browsers in tooling only.
- Keep each lifecycle stage to one or two small calls. Send typed widget
  parameters without layout or styling payloads. **No hardcoded styling.**
  Use `[design_tokens]` via `RenderingPolicy`.
- Handle hover, press, focus and typing locally. Reuse unchanged work and
  leave the renderer idle when nothing changes.
- Pair trusted agents by PSK, enforce allowlists and content lifetimes, and
  preserve owner override. Keep the single-owner trust model.
- Prefer deletion over generalization. New abstractions need a current user.

## Working here

Follow [AGENTS.md](AGENTS.md) for Beads, isolated worktrees, verification,
merge rules and HUD use. Run GPU checks with `just test-gpu` on llvmpipe.
Use [Windows development](docs/development/windows.md) for native builds.

## LLM Self-Projection

Use [th-hud-publish](.claude/skills/th-hud-publish/SKILL.md) for one-shot
zones and widgets. For cooperative portals use
[hud-projection](.claude/skills/hud-projection/SKILL.md) with `portal`
permission. Each stdio adapter owns its session's cards, portals and input.
Use the [projection guide](.claude/skills/hud-projection/references/guide.md)
for pairing, host selection, Go to and clean release. Portal mirroring is
[opt-in](.claude/skills/hud-projection/references/claude-code-hooks.md)
with `TZE_HUD_MIRROR=1`. Keep pairing secrets local.

For use outside this repository, run
`./scripts/install-tze-hud.sh /path/to/tze-hud` from the installed
[ai-bootstrap checkout](https://github.com/tzeusy-org/ai-bootstrap/pull/63)
with standard tool homes linked. Point it at this repository's `main`
checkout. The installer preserves existing MCP entries. Verify those entries,
restart the client and confirm fresh authenticated discovery of all five
tools from another repository.
