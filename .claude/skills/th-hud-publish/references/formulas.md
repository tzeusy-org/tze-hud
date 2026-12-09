# Recipes

## Review then decide
Link first (primary: chord+Enter opens page, ends visit), label-only answers (chord+digit), review `ttl_ms`, max `wait_ms`. Expiry is not consent.
<!-- tool: hud_publish -->
```json
{"surface":"zone:notification-area","key":"<session>:review","content":{"title":"PR","body":"Diff","actions":[{"label":"Open","url":"https://example.com/1"},{"label":"Approve"},{"label":"Hold"}]},"ttl_ms":900000,"wait_ms":55000}
```

## Dead-man card
Push each progress point (no actions); shows only on stall. End via `hud_clear {surface,key}` or same-key outcome card.
<!-- tool: hud_publish -->
```json
{"surface":"zone:notification-area","key":"<session>:stall","content":{"body":"Stalled","urgency":2},"delay_ms":300000,"ttl_ms":60000}
```

## Run tile
Only if `hud_surfaces` lists an `elapsed` widget (else skip; never publish to a missing surface). End with `hud_clear` + outcome card.
<!-- tool: hud_publish -->
```json
{"surface":"widget:<elapsed>","params":{"started_ms_ago":0,"label":"Tests","severity":"info"}}
```
