# Connect a native client to the HUD over HTTP

Use this setup to try the five [MCP tools](../api.md#mcp-tools) directly
from Claude Code or Codex on Windows or macOS. It skips the Python adapter
and its session hooks. The [runtime HTTP test](../../crates/tze_hud_runtime/src/mcp.rs)
`mcp_sessions_are_issued_ended_and_refused_over_http` covers the server.
On Windows 11, native Claude Code 2.1.346 (`claude -p`) discovered all five
tools, listed the notification area and displayed the scoped card below
over loopback HTTP. The owner confirmed both the caption and the title
on 2026-12-12. This check did not exercise `hud_input`, `hud_hold` or
`hud_clear`.

**Use a finite TTL.** In that check, the Claude session ended about three
seconds after publication. The process exited normally, but the card stayed
visible for its full 15 seconds. No HTTP trace was captured, so whether the
HUD received `DELETE /mcp` is unknown. Interactive exit remains untested.

## Configure one client

Use an [existing pairing](windows-install.md#pair-an-agent) with notification
access. No admin grant is needed. The examples assume the HUD runs on the
same machine at the default port. For a custom port or a
[remote HUD](windows-install.md#remote-agents), substitute the trusted
`/mcp` URL from pairing. Keep plain HTTP on loopback or the private tailnet.

Have your secret manager supply the paired key as `HUD_MCP_PSK` to the
client process, without the `Bearer ` prefix. Use a trusted workspace and
check the destination before granting access. Keep the key out of config
files, prompts, command lines and logs.

**Claude Code.** In a private test directory without the stdio entry, use
[environment expansion in `.mcp.json`](https://code.claude.com/docs/en/mcp#environment-variable-expansion-in-mcpjson).

```json
{
  "mcpServers": {
    "hud": {
      "type": "http",
      "url": "http://127.0.0.1:9090/mcp",
      "headers": {"Authorization": "Bearer ${HUD_MCP_PSK}"}
    }
  }
}
```

**Codex.** Add this [HTTP server](https://developers.openai.com/codex/mcp)
to the client's `~/.codex/config.toml`.

```toml
[mcp_servers.hud]
url = "http://127.0.0.1:9090/mcp"
bearer_token_env_var = "HUD_MCP_PSK"
```

## Check the live session

1. Start a fresh native session with the HUD visible. Use the new server's
   `hud_surfaces` tool. Stop if `zone:notification-area` is absent.
2. Call `hud_publish` in that same session with the following arguments.
   The HUD accepts a zone's `display_name` only on a scoped call, so the
   caption checks that the client returned the session header.

   ```json
   {
     "surface": "zone:notification-area",
     "display_name": "Native check",
     "content": {"title": "HTTP connected"},
     "ttl_ms": 15000
   }
   ```

3. Confirm the caption and title on screen. Quit the client before expiry.
   A client that sends an authenticated `DELETE /mcp` with its session ID
   gets HTTP 202 and releases the card immediately. Otherwise let the card
   expire. Record the OS, client version, card visibility and release
   behavior separately. Expiry alone cannot confirm explicit release.

The client must send bearer authentication on each request and retain
the `Mcp-Session-Id` response header from `initialize` for subsequent
requests. Omitting it shares the agent's unscoped input and holdings.
If the server rejects `display_name`, check header support before sending
more cards. A bare HTTP 404 for an ended session requires a fresh
`initialize`. See [session ownership and expiry](../api/identity.md).
