# Show a render preview in picture-in-picture

A resident producer can show independently usable still images at 1–15 fps in
`zone:pip`. The HUD fits the whole image inside the owner's rounded pip, with
transparent unused space. Existing display assignment, layer, placement and
resize controls apply. There is no audio, presentation clock or playback queue.

## Connecting a producer

Use the existing authenticated [resident session](../api.md#grpc-resident-sessions).
Check `SessionEstablished.live_surface` first. False or absent means unavailable.
Production requires both upload and pip publishing permissions. Only an existing
`*` grant supplies upload through [agents.toml](identity.md). Granting this
widens access to all non-admin capabilities and requires an owner decision.

1. Send `OpenLiveSurface` with positive width ≤1280, height ≤720, integer fps
   1–15, lowercase encoding and `shared_memory`. One runtime-wide stream can
   reserve capacity. On success `RequestResult.live` contains an opaque
   `stream_id`. A local shared-memory open also returns a private mapping name.
   Neither step touches the existing pip.
2. Send a complete `PushLiveFrame` with that ID, a positive increasing
   `frame_sequence` and packed `pixels`. For shared memory, write a slot and
   send an empty pixel body for that sequence over the loopback session.
   Use the [ring helper](../../crates/tze_hud_protocol/src/live_ring.rs).
   The session envelope sequence remains contiguous. Assign it only when sending.
   Missing frame numbers are fine. Frames get no reply.
3. Send `QueryLiveSurface` with the ID. Wait for `live.ready` before publishing.
   `admitted_sequence` reports structural admission only. A bad compressed body
   can fail later. Only the opening session may push, query or close.
4. Publish the ID once using the resident ZoneContent live_surface string or
   [hud_publish](../api.md#mcp-tools) from the same current pairing. During the
   unbound reservation, pip discovery includes `live_surface` for that pairing.
   For MCP, send only the reference and publication options as shown below.

```json
{"surface":"zone:pip","content":{"type":"live_surface","stream_id":"<id from OpenLiveSurface>"},"ttl_ms":30000}
```

5. Renew with Hold. Clear the holding or send `CloseLiveSurface` with the ID
   when done. Keep the producer connected while the preview is displayed.
   Use a static image for a persistent final result.

Open, query and close return ordinary sequenced RequestResult transactions.
Unknown, foreign, expired, unready or already-bound publication references fail
with `INVALID_ARGUMENT` without displacing current content. Missing grants yield
`NOT_ALLOWED`. For `BUDGET_EXCEEDED`, wait for the prior stream and its GPU
work to retire before trying a new Open transaction.

## Formats and bounds

| Encoding | gRPC | Shared memory | Layout |
|---|---|---|---|
| rgba8 | Yes | Yes | Tightly packed straight sRGB RGBA |
| nv12 | Yes | Yes | Even dimensions, Y then interleaved UV, BT.709 limited range |
| jpeg | Yes | No | One complete image matching the open dimensions |
| qoi | Yes | No | One complete image matching the open dimensions |

Keep the entire envelope within 4 MiB. The ingress limit is 60 MiB/s with a
4 MiB burst. The runtime coalesces pending images and caps Simplified refresh at
5 fps. Slow readers lose intermediate frames. Neither frame arrival nor a
successful query implies GPU submission or physical presentation.

## Lifetime

Open expires unbound after 10 seconds. Publish immediately, with no scheduling
or absolute expiry. Omitted TTL (including gRPC scalar zero) means 30 seconds.
MCP explicit zero is invalid. Positive Publish and Hold TTLs are limited to
60 seconds. A Hold covering a live pip must use 1–60,000 ms and updates the
whole eligible set atomically, including pending static content. Frames never
renew it. Replacing the live holding, losing either owning session or changing
the pairing retires its ID. Reopen after reconnect.

Three seconds without newer structurally admitted input retires the binding.
Pixels older than three seconds disappear even if undecodable input continues.
Hiding stops drawing and uploading while ingress and expiry continue. Safe mode
discards updates and pauses the clocks within the suspension cap.

## Reference run

Build the [Rust example](../../crates/tze_hud_protocol/examples/live_preview.rs)
with `cargo build --release -p tze_hud_protocol --example live_preview`.
Pipe the paired key directly from the operator's secret provider to its standard
input. Arguments are the gRPC endpoint, agent identity, `grpc` or `shm`, and
fps. Do not place the key in arguments or logs. This run takes over the pip.

For each transport use 1, 5 and 15 for separate 60-second 720p runs. On the
Windows hardware under test, collect the runtime's `tze_hud_live_preview` info
events by sequence. Count unique submissions over scheduled updates and compute
nearest-rank p95 of `latency_us`. Acceptance requires ≥95% submitted and p95
within one requested period plus 16 ms, with stable memory after warm-up.
Use `grpc 60` for 30 two-second overdrive trials with fresh opens. Require p95
heartbeat and Clear each ≤250 ms. Record adapter, memory high water, drops,
control timing and owner assessment separately. A software run checks correctness.
