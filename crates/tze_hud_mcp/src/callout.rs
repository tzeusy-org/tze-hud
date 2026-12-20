//! MCP parsing and admission for `callout:overlay`.

use serde::Deserialize;
use serde_json::Value;
use tze_hud_scene::{
    CalloutAnchor, CalloutError, CalloutPayload, CalloutRadius, CalloutShape, CalloutTargetSpec,
    CalloutTone, DEFAULT_CALLOUT_TTL_MS,
};

use crate::error::McpError;
use crate::tools::{
    PublishParams, ToolCtx, check_not_safe_mode, check_scope_live, ensure_lease, existing_lease,
    invalid, ok_with_expiry, tool_err,
};
use crate::types::McpResult;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCalloutContent {
    target: String,
    shape: String,
    rect: Option<[f32; 4]>,
    point: Option<[f32; 2]>,
    from: Option<[f32; 2]>,
    to: Option<[f32; 2]>,
    radius: Option<String>,
    label: Option<String>,
    tone: Option<String>,
}

pub(crate) fn callout_err(e: CalloutError) -> McpError {
    tool_err(e.code, e.hint)
}

fn parse_target(target: &str) -> McpResult<CalloutTargetSpec> {
    if target == "foreground" {
        return Ok(CalloutTargetSpec::Foreground);
    }
    if target == "display:primary" {
        return Ok(CalloutTargetSpec::DisplayPrimary);
    }
    if let Some(key) = target.strip_prefix("display:")
        && !key.trim().is_empty()
    {
        return Ok(CalloutTargetSpec::DisplayKey(key.to_owned()));
    }
    Err(invalid(
        "callout target must be \"foreground\", \"display:primary\", or \"display:<key>\"",
    ))
}

fn parse_radius(radius: Option<&str>) -> McpResult<CalloutRadius> {
    match radius {
        None | Some("m") => Ok(CalloutRadius::M),
        Some("s") => Ok(CalloutRadius::S),
        Some("l") => Ok(CalloutRadius::L),
        Some(_) => Err(invalid("callout radius must be \"s\", \"m\", or \"l\"")),
    }
}

fn parse_tone(tone: Option<&str>) -> McpResult<CalloutTone> {
    match tone {
        None | Some("accent") => Ok(CalloutTone::Accent),
        Some("info") => Ok(CalloutTone::Info),
        Some("caution") => Ok(CalloutTone::Caution),
        Some("danger") => Ok(CalloutTone::Danger),
        Some(_) => Err(invalid(
            "callout tone must be \"accent\", \"info\", \"caution\", or \"danger\"",
        )),
    }
}

pub(crate) fn parse_callout_content(content: Option<Value>) -> McpResult<CalloutPayload> {
    let value = content.ok_or_else(|| {
        invalid(
            "callout:overlay requires content {target, shape, rect|point|from/to, label?, tone?}",
        )
    })?;
    let raw: RawCalloutContent =
        serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
    let target = parse_target(&raw.target)?;
    let tone = parse_tone(raw.tone.as_deref())?;
    let shape = match raw.shape.as_str() {
        "box" => {
            if raw.point.is_some() || raw.from.is_some() || raw.to.is_some() || raw.radius.is_some()
            {
                return Err(invalid("box callout takes rect only"));
            }
            let rect = raw
                .rect
                .ok_or_else(|| invalid("box callout requires rect: [x, y, w, h]"))?;
            CalloutShape::Box { rect }
        }
        "ring" | "spot" => {
            if raw.rect.is_some() || raw.from.is_some() || raw.to.is_some() {
                return Err(invalid("ring/spot callout takes point and optional radius"));
            }
            let point = raw
                .point
                .ok_or_else(|| invalid("ring/spot callout requires point: [x, y]"))?;
            let radius = parse_radius(raw.radius.as_deref())?;
            if raw.shape == "ring" {
                CalloutShape::Ring { point, radius }
            } else {
                CalloutShape::Spot { point, radius }
            }
        }
        "arrow" => {
            if raw.rect.is_some() || raw.radius.is_some() {
                return Err(invalid("arrow callout takes to/point and optional from"));
            }
            if raw.point.is_some() && raw.to.is_some() {
                return Err(invalid(
                    "arrow callout accepts either point or to, not both",
                ));
            }
            let to = raw
                .to
                .or(raw.point)
                .ok_or_else(|| invalid("arrow callout requires to (or point): [x, y]"))?;
            CalloutShape::Arrow { from: raw.from, to }
        }
        _ => {
            return Err(invalid(
                "callout shape must be \"box\", \"ring\", \"spot\", or \"arrow\"",
            ));
        }
    };
    let payload = CalloutPayload {
        target,
        shape,
        label: raw.label,
        tone,
    };
    tze_hud_scene::callout::validate_callout_payload(&payload).map_err(callout_err)?;
    Ok(payload)
}

pub(crate) async fn publish_callout(ctx: &ToolCtx<'_>, p: PublishParams) -> McpResult<Value> {
    let payload = parse_callout_content(p.content)?;
    let ttl_ms = p.ttl_ms.unwrap_or(DEFAULT_CALLOUT_TTL_MS);
    tze_hud_scene::callout::validate_callout_ttl(ttl_ms).map_err(callout_err)?;
    let delay_ms = p.delay_ms.unwrap_or(0);
    if delay_ms > tze_hud_scene::MAX_CALLOUT_DELAY_MS {
        return Err(tool_err(
            "TIMESTAMP_TOO_FUTURE",
            format!(
                "delay_ms must be <= {}",
                tze_hud_scene::MAX_CALLOUT_DELAY_MS
            ),
        ));
    }
    let key = p.key.filter(|k| !k.is_empty());
    if let Some(ref k) = key {
        tze_hud_scene::callout::validate_callout_key(k).map_err(callout_err)?;
    }

    // Resolve foreground HWND at admission (outside the scene lock).
    let anchor = match &payload.target {
        CalloutTargetSpec::Foreground => {
            let fg = ctx
                .foreground_resolver
                .and_then(|r| r.resolve_foreground())
                .ok_or_else(|| {
                    tool_err(
                        "CONTENT_REJECTED",
                        "no eligible foreground window; use display:primary",
                    )
                })?;
            CalloutAnchor::Window {
                hwnd: fg.hwnd,
                pid: fg.pid,
                rect: fg.rect,
                occluded_by_foreground: false,
                hidden_or_minimized: false,
            }
        }
        CalloutTargetSpec::DisplayPrimary => CalloutAnchor::DisplayPrimary,
        CalloutTargetSpec::DisplayKey(k) => CalloutAnchor::DisplayKey(k.clone()),
    };

    let receipt = {
        let mut scene = ctx.scene.lock().await;
        check_not_safe_mode(ctx)?;
        check_scope_live(ctx)?;
        existing_lease(ctx, &scene)?;
        let receipt = scene
            .publish_callout(ctx.owner, None, key, payload, anchor, ttl_ms, delay_ms)
            .map_err(callout_err)?;
        ensure_lease(ctx, &mut scene)?;
        receipt
    };
    ctx.render_wake.notify();
    Ok(ok_with_expiry(Some(receipt.expires_in_ms)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{CallerContext, McpConfig, McpServer};
    use serde_json::json;
    use std::sync::Arc;
    use tze_hud_scene::config::AgentDirectory;
    use tze_hud_scene::types::Rect;
    use tze_hud_scene::{
        Clock, ForegroundWindowAnchor, ForegroundWindowResolver, SceneGraph, TestClock,
    };

    #[derive(Debug)]
    struct FixedForeground(Option<ForegroundWindowAnchor>);
    impl ForegroundWindowResolver for FixedForeground {
        fn resolve_foreground(&self) -> Option<ForegroundWindowAnchor> {
            self.0
        }
    }

    async fn call_tool(server: &McpServer, ctx: &CallerContext, name: &str, args: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        });
        let raw = server.dispatch(&req.to_string(), ctx).await;
        let resp: Value = serde_json::from_str(&raw).unwrap();
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[tokio::test]
    async fn callout_discover_publish_hold_clear_and_foreground_resolution() {
        let clock = Arc::new(TestClock::new(10_000));
        let scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        let mut dir = AgentDirectory::default();
        dir.insert(
            "agent-all",
            tze_hud_scene::config::hash_psk("psk-all"),
            vec!["*".into()],
        );
        dir.insert(
            "agent-no-callout",
            tze_hud_scene::config::hash_psk("psk-no"),
            vec!["publish_zone:*".into()],
        );

        let fg = ForegroundWindowAnchor {
            hwnd: 0x1234,
            pid: 555,
            rect: Rect::new(100.0, 50.0, 800.0, 600.0),
        };
        let server = McpServer::new(scene)
            .with_config(McpConfig::with_agents(dir.shared()))
            .with_foreground_resolver(Arc::new(FixedForeground(Some(fg))));

        let all = CallerContext::with_bearer("psk-all");
        let no = CallerContext::with_bearer("psk-no");

        // Discovery includes callout:overlay for `*` and omits it for `zone:*` only
        let s_all = call_tool(&server, &all, "hud_surfaces", json!({})).await;
        assert!(
            s_all["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["s"] == "callout:overlay")
        );
        let s_no = call_tool(&server, &no, "hud_surfaces", json!({})).await;
        assert!(
            !s_no["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["s"] == "callout:overlay")
        );

        // Unauthorized publish returns NOT_ALLOWED
        let denied = call_tool(
            &server,
            &no,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "content": { "target": "foreground", "shape": "box", "rect": [0.1, 0.1, 0.2, 0.2] }
            }),
        )
        .await;
        assert_eq!(denied["code"], "NOT_ALLOWED");

        // Publish foreground box with key and label
        let pub_ok = call_tool(
            &server,
            &all,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "key": "step-1",
                "ttl_ms": 6000,
                "content": {
                    "target": "foreground",
                    "shape": "box",
                    "rect": [0.2, 0.3, 0.15, 0.08],
                    "label": "Click Apply",
                    "tone": "caution"
                }
            }),
        )
        .await;
        assert_eq!(pub_ok["ok"], true);
        assert_eq!(pub_ok["expires_in_ms"], 6000);

        // Discovery shows held + expires_in_ms
        let s_held = call_tool(&server, &all, "hud_surfaces", json!({})).await;
        let entry = s_held["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["s"] == "callout:overlay")
            .unwrap();
        assert_eq!(entry["held"], true);
        assert_eq!(entry["expires_in_ms"], 6000);

        // Hold rejects 0 (indefinite) and accepts finite 15000
        let hold_zero = call_tool(
            &server,
            &all,
            "hud_hold",
            json!({ "surface": "callout:overlay", "ttl_ms": 0 }),
        )
        .await;
        assert_eq!(hold_zero["code"], "INVALID_ARGUMENT");

        let hold_ok = call_tool(
            &server,
            &all,
            "hud_hold",
            json!({ "surface": "callout:overlay", "ttl_ms": 15000 }),
        )
        .await;
        assert_eq!(hold_ok["ok"], true);
        assert_eq!(hold_ok["expires_in_ms"], 15000);

        // Second keyed arrow callout on display:primary + selective key clear
        let arrow_ok = call_tool(
            &server,
            &all,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "key": "step-2",
                "content": { "target": "display:primary", "shape": "arrow", "point": [0.5, 0.5] }
            }),
        )
        .await;
        assert_eq!(arrow_ok["ok"], true);

        let clr_one = call_tool(
            &server,
            &all,
            "hud_clear",
            json!({ "surface": "callout:overlay", "key": "step-1" }),
        )
        .await;
        assert_eq!(clr_one["ok"], true);
        // step-2 still held
        let s_after_one = call_tool(&server, &all, "hud_surfaces", json!({})).await;
        let entry = s_after_one["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["s"] == "callout:overlay")
            .unwrap();
        assert_eq!(entry["held"], true);

        // Clear all releases remaining
        let clr_all = call_tool(
            &server,
            &all,
            "hud_clear",
            json!({ "surface": "callout:overlay" }),
        )
        .await;
        assert_eq!(clr_all["ok"], true);
        let s_after_all = call_tool(&server, &all, "hud_surfaces", json!({})).await;
        let entry = s_after_all["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["s"] == "callout:overlay")
            .unwrap();
        assert!(entry.get("held").is_none());
    }

    #[tokio::test]
    async fn foreground_callout_rejected_without_eligible_window() {
        let server = McpServer::new(SceneGraph::new(1920.0, 1080.0))
            .with_config(McpConfig::with_psk("dev"))
            .with_foreground_resolver(Arc::new(FixedForeground(None)));
        let ctx = CallerContext::with_bearer("dev");
        let res = call_tool(
            &server,
            &ctx,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "content": { "target": "foreground", "shape": "ring", "point": [0.5, 0.5] }
            }),
        )
        .await;
        assert_eq!(res["code"], "CONTENT_REJECTED");

        // delay_ms > MAX rejected before foreground lookup
        let too_late = call_tool(
            &server,
            &ctx,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "delay_ms": 999_999,
                "content": { "target": "foreground", "shape": "ring", "point": [0.5, 0.5] }
            }),
        )
        .await;
        assert_eq!(too_late["code"], "TIMESTAMP_TOO_FUTURE");

        // wait_ms and unknown content fields rejected
        let wait_bad = call_tool(
            &server,
            &ctx,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "wait_ms": 1000,
                "content": { "target": "display:primary", "shape": "ring", "point": [0.5, 0.5] }
            }),
        )
        .await;
        assert_eq!(wait_bad["code"], "INVALID_ARGUMENT");
    }

    #[tokio::test]
    async fn suspended_lease_refuses_callout_publish_without_mutating_scene() {
        let clock = Arc::new(TestClock::new(10_000));
        let scene = Arc::new(tokio::sync::Mutex::new(SceneGraph::new_with_clock(
            1920.0,
            1080.0,
            clock.clone(),
        )));
        let server = McpServer::with_shared_scene(Arc::clone(&scene))
            .with_config(McpConfig::with_psk("dev"));
        let ctx = CallerContext::with_bearer("dev");

        // First publish establishes lease; suspend lease directly while safe_mode flag stays false
        let first = call_tool(
            &server,
            &ctx,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "key": "k1",
                "content": { "target": "display:primary", "shape": "spot", "point": [0.5, 0.5] }
            }),
        )
        .await;
        assert_eq!(first["ok"], true);
        {
            let mut g = scene.lock().await;
            g.suspend_all_leases(clock.now_millis());
        }
        let v_before = scene.lock().await.version;
        let denied = call_tool(
            &server,
            &ctx,
            "hud_publish",
            json!({
                "surface": "callout:overlay",
                "key": "k2",
                "content": { "target": "display:primary", "shape": "spot", "point": [0.2, 0.2] }
            }),
        )
        .await;
        assert_eq!(denied["code"], "SAFE_MODE_ACTIVE");
        let g = scene.lock().await;
        assert_eq!(g.version, v_before);
        assert_eq!(g.active_callouts().len(), 1);
    }
}
