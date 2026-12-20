# Declarative Block Cards

Publish structured, token-styled cards on **`zone:notification-area`** (via optional `blocks` on notification content, with full `actions`/`reply`/`wait_ms`/`key` support) or **`zone:pip`** (display-only, owner-resizable `block_card`; `type` is inferred whenever `content` carries `"blocks"`).

## Hard Caps & Error Codes

- `1..=8` blocks on `zone:pip`, `0..=8` on `zone:notification-area` (`> 8` → `CONTENT_REJECTED`).
- `<= 4,096` deterministic measured bytes (`CONTENT_REJECTED`).
- `<= 1` `image` block per card (`CONTENT_REJECTED`).
- `<= 16` annotations on an `image` block (`INVALID_ARGUMENT`).
- `blocks` on `zone:alert-banner` → `CONTENT_REJECTED`. `wait_ms` on `zone:pip` → `INVALID_ARGUMENT`.
- Unknown keys, unsupported block kinds, non-finite numbers, control characters (except `\n` in `text`), or out-of-range `0..1` coordinates → `INVALID_ARGUMENT`.

## Semantic Tones (Token-Only)

`tone` (optional, default `"neutral"`): `"neutral"` | `"muted"` | `"primary"` | `"ok"` | `"warn"` | `"error"`.

## Five Block Kinds (`"t"`)

| Kind | Fields |
|---|---|
| `text` | `{ "t": "text", "text": "1..=512 B (\\n ok)", "tone"?, "max_lines"?: 1..=6 (default 3) }` |
| `kv` | `{ "t": "kv", "rows": [{ "k": "1..=32 B", "v": "1..=96 B", "tone"? }] (1..=6) }` |
| `sparkline` | `{ "t": "sparkline", "values": [1..=64 finite f32], "label"?: <=32 B, "unit"?: <=8 B, "tone"?, "y_min"?, "y_max"? }` |
| `bar` | `{ "t": "bar", "segments": [{ "value": >0, "tone"?, "label"?: <=24 B }] (1..=8), "label"?: <=32 B }` |
| `image` | `{ "t": "image", "resource_id": "<64-char hex>", "aspect_ratio"?: 0.25..=4.0, "max_height_dp"?: 48..=320, "caption"?: <=96 B, "annotations"?: [0..=16] }` |

### Image Provenance & `0..1` Vector Annotations

Upload raster bytes first via same-pairing gRPC `ResourceUpload*`; pass its 64-character hex BLAKE3 `resource_id` in the `image` block. Unknown or cross-pairing IDs fail closed with `INVALID_ARGUMENT`.

Annotations use normalized `0..1` coordinates within the rendered image rectangle (`"label"` optional `<= 32 B`, `"tone"` optional):

- `{"shape":"box","rect":[x,y,w,h],"label"?,"tone"?}` (`x+w <= 1`, `y+h <= 1`, `w,h > 0`)
- `{"shape":"ring","point":[x,y],"r":0.005..=0.5,"label"?,"tone"?}`
- `{"shape":"spot","point":[x,y],"label"?,"tone"?}`
- `{"shape":"arrow","from":[x1,y1],"to":[x2,y2],"label"?,"tone"?}` (length `>= 1e-3`)

## Clipped Receipts

When everything fits, `clipped` is omitted. Overflow reports exact drawn character counts (or rendered block count) under `"title"`, `"body"`, `"blocks[i].text"`, `"blocks[i].v"`, `"blocks[i].caption"`, `"blocks"`, and `"actions"`.

## Example (`zone:pip`)

<!-- tool: hud_publish -->
```json
{
  "surface": "zone:pip",
  "content": {
    "title": "Build Health",
    "blocks": [
      {"t": "kv", "rows": [{"k": "branch", "v": "main", "tone": "ok"}]},
      {"t": "sparkline", "label": "p99", "unit": "ms", "tone": "primary", "values": [12, 14, 11, 9]},
      {"t": "bar", "label": "suite", "segments": [{"value": 98, "tone": "ok", "label": "pass"}, {"value": 2, "tone": "error", "label": "fail"}]}
    ]
  },
  "ttl_ms": 60000
}
```
